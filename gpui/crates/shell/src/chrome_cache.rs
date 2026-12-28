//! Sibling cache boundaries: dirty composer descendants cannot invalidate chrome.
//!
//! Invalidation inputs (all state notifications fan out through Shell::observe_self):
//! - Catalog/order/placement/name/color, active workspace/tab, task selection:
//!   owner observer and Shell navigation/session/park actions.
//! - Tab titles come from pane observers. Attention deltas invalidate their visible chrome.
//! - Task attention/lifecycle/title/timestamp/location, worker reports and tab
//!   task identity: host observer, sidebar roster observer, saved-facts completion.
//! - Woke badges, pulse: owner notifications; pulse uses its dedicated three-view event.
//! - Usage open/limits/badge: toggle_usage and sync_usage (including host limits).
//! - Theme/typography: Theme global observer. Bounds/text style: GPUI cache key.
//! - Waiting age and time-dependent usage tooltip: the existing 5s spine clock.
//! - Browser state: the task host stream invalidates only its bar and evidence view.
//!
//! Rail inputs survive geometry-only redraws; the panel's projection survives
//! Shell notifications unless its store revision, location, filter, directory
//! snapshot or worktree rows change. Directory identities refresh outside render
//! on task revision/path-set changes, including workspace and worktree paths.
//! Missing worktrees are checked on the same 5s tick; only changed presence
//! invalidates the rail. Slides notify their viewport, never Shell/chrome.
//!
//! Shared bar facts also serve the slide's layout. Action handlers keep reading
//! fresh projections: they can change selection before notification delivery.
use super::*;

// Iced's Event::Tick subscription (src/main.rs) refreshes waiting ages every 5s.
pub(super) const AGE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy)]
enum Region {
    Spine,
    Strip,
    Bar,
    BrowserEvidence,
    TaskRail,
}
struct ChromeView {
    shell: gpui::WeakEntity<Shell>,
    region: Region,
}
impl Render for ChromeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.shell
            .update(cx, |shell, cx| match self.region {
                Region::Spine => shell.spine(cx).into_any_element(),
                Region::Strip => shell.session_strip(cx).into_any_element(),
                Region::Bar => shell.workspace_bar(cx).into_any_element(),
                Region::BrowserEvidence => shell
                    .browser_evidence_view(window, cx)
                    .unwrap_or_else(|| div().into_any_element()),
                Region::TaskRail => shell
                    .task_panel
                    .as_ref()
                    .map(|panel| {
                        task_panel::rail_view(panel, shell.chrome.task_input(shell, cx), cx)
                    })
                    .unwrap_or_else(|| div().into_any_element()),
            })
            .unwrap_or_else(|_| div().into_any_element())
    }
}
pub(super) struct Chrome {
    spine: Entity<ChromeView>,
    strip: Entity<ChromeView>,
    bar: Entity<ChromeView>,
    browser_evidence: Entity<ChromeView>,
    task_rail: Entity<ChromeView>,
    attention: RefCell<Option<Rc<notifications::AttentionSnapshot>>>,
    spine_age_due: std::cell::Cell<Option<std::time::SystemTime>>,
    spine_usage_hint: RefCell<String>,
    spine_tasks: RefCell<Option<SpineTasks>>,
    bar_input: RefCell<Option<Rc<workspace_bar::Input>>>,
    task_input: RefCell<Option<Rc<task_panel::Inputs>>>,
    task_rail_visible: std::cell::Cell<bool>,
}
impl Chrome {
    pub(super) fn new(cx: &mut Context<Shell>) -> Self {
        let shell = cx.weak_entity();
        let mut view = |region| {
            cx.new(|_| ChromeView {
                shell: shell.clone(),
                region,
            })
        };
        Self {
            spine: view(Region::Spine),
            strip: view(Region::Strip),
            bar: view(Region::Bar),
            browser_evidence: view(Region::BrowserEvidence),
            task_rail: view(Region::TaskRail),
            attention: RefCell::new(None),
            spine_age_due: std::cell::Cell::new(None),
            spine_usage_hint: RefCell::default(),
            spine_tasks: RefCell::default(),
            bar_input: RefCell::new(None),
            task_input: RefCell::new(None),
            task_rail_visible: std::cell::Cell::new(false),
        }
    }
    /// Shell's state notifications cover catalog/order/color, selection, task and
    /// worker snapshots, pane attention/title/running state, usage and pulse.
    pub(super) fn invalidate(&self, cx: &mut App) {
        self.invalidate_task_rail(cx);
        self.attention.borrow_mut().take();
        self.invalidate_pulse(cx);
    }
    /// Only these three views read the attention phase. Navigation shares the
    /// bar input, so discard it even if the bar has not painted yet.
    pub(super) fn redraw_strip(&self, cx: &mut App) {
        self.strip.update(cx, |_, cx| cx.notify());
    }

    pub(super) fn redraw_bar(&self, cx: &mut App) {
        self.bar_input.borrow_mut().take();
        self.bar.update(cx, |_, cx| cx.notify());
    }

    pub(super) fn redraw_browser_bar(&self, cx: &mut App) {
        self.bar.update(cx, |_, cx| cx.notify());
    }

    pub(super) fn redraw_browser_evidence(&self, cx: &mut App) {
        self.browser_evidence.update(cx, |_, cx| cx.notify());
    }

    pub(super) fn browser_evidence(&self) -> impl IntoElement + use<> {
        self.browser_evidence.clone()
    }

    pub(super) fn invalidate_attention(
        &self,
        changed: notifications::AttentionChanged,
        cx: &mut App,
    ) {
        self.attention.borrow_mut().take();
        if changed.spine {
            self.spine.update(cx, |_, cx| cx.notify());
        }
        if changed.strip {
            self.redraw_strip(cx);
        }
        if changed.bar {
            self.bar_input.borrow_mut().take();
            self.bar.update(cx, |_, cx| cx.notify());
        }
    }
    pub(super) fn invalidate_pulse(&self, cx: &mut App) {
        self.bar_input.borrow_mut().take();
        for view in [&self.spine, &self.strip, &self.bar] {
            view.update(cx, |_, cx| cx.notify());
        }
    }
    pub(super) fn invalidate_task_rail(&self, cx: &mut App) {
        self.task_input.borrow_mut().take();
        self.redraw_task_rail(cx);
    }
    pub(super) fn redraw_task_rail(&self, cx: &mut App) {
        if self.task_rail_visible.get() {
            self.task_rail.update(cx, |_, cx| cx.notify());
        }
    }
    pub(super) fn archive_busy_tasks_changed(
        &self,
        panel: &Entity<task_panel::TaskPanel>,
        host: &Entity<task_host::TaskHostOwner>,
        before: &[String],
        cx: &mut App,
    ) {
        if !self.task_rail_visible.get() {
            return;
        }
        let changed = self.task_input.borrow().as_ref().is_some_and(|inputs| {
            let panel = panel.read(cx);
            !inputs.compact
                && panel.cached_stopped_count(inputs, before)
                    != panel.cached_stopped_count(inputs, host.read(cx).archive_busy_tasks())
        });
        if changed {
            self.redraw_task_rail(cx);
        }
    }

    pub(super) fn set_task_rail_visible(&self, visible: bool, cx: &mut App) {
        if self.task_rail_visible.replace(visible) != visible && visible {
            self.invalidate_task_rail(cx);
        }
    }
    pub(super) fn attention(
        &self,
        shell: &Shell,
        cx: &App,
    ) -> Rc<notifications::AttentionSnapshot> {
        self.attention
            .borrow_mut()
            .get_or_insert_with(|| Rc::new(shell.attention_snapshot(cx)))
            .clone()
    }
    pub(super) fn bar_input(&self, shell: &Shell, cx: &App) -> Rc<workspace_bar::Input> {
        self.bar_input
            .borrow_mut()
            .get_or_insert_with(|| {
                Rc::new(shell.bar_input_with_attention(cx, &self.attention(shell, cx)))
            })
            .clone()
    }
    fn task_input(&self, shell: &Shell, cx: &App) -> Rc<task_panel::Inputs> {
        self.task_input
            .borrow_mut()
            .get_or_insert_with(|| Rc::new(shell.task_inputs(cx)))
            .clone()
    }
    pub(super) fn spine_tasks(
        &self,
        shell: &Shell,
        cx: &App,
        suppressed: &HashSet<String>,
        now: std::time::SystemTime,
    ) -> Vec<spine::AttentionRow> {
        use gitterm_core::tasks::{TaskRecord, TaskStore, WorkspaceLocationIdentity};
        use std::sync::Arc;

        let roster = shell.roster_facts.as_ref();
        let store = task_panel::host(cx).and_then(|host| host.store().as_ref());
        let locations = shell.workspaces.iter().map(|state| {
            let id = state.workspace.id;
            let sidebar = if roster.is_some_and(|facts| facts.workspace_tasks.contains_key(&id)) {
                None
            } else {
                shell.work_sidebars.get(&id)
            };
            SpineTaskLocation {
                id,
                root: shell.data.terminal_cwd(id, cx),
                sidebar: sidebar
                    .map(|sidebar| (sidebar.entity_id(), sidebar.read(cx).shell_inputs().0)),
            }
        });
        let mut cache = self.spine_tasks.borrow_mut();

        let rebuild = cache.as_ref().is_none_or(|previous| {
            previous.suppressed != *suppressed
                || previous.locations.iter().cloned().ne(locations.clone())
                || match (previous.roster_revision.as_ref(), roster) {
                    (Some(old), Some(new)) => !Arc::ptr_eq(old, &new.task_revision),
                    (None, None) => false,
                    _ => true,
                }
                || {
                    #[cfg(test)]
                    {
                        // Fixtures also replace roster fields directly.
                        match (previous.fixture_roster.as_ref(), roster) {
                            (Some(old), Some(new)) => old.as_ptr() != Arc::as_ptr(new),
                            _ => false,
                        }
                    }
                    #[cfg(not(test))]
                    {
                        false
                    }
                }
                || match (previous.store.as_deref(), store) {
                    (Some(old), Some(new)) => {
                        old.revision() != new.revision() && old.tasks() != new.tasks()
                    }
                    (None, None) => false,
                    _ => true,
                }
        });

        if rebuild {
            let locations: Vec<_> = locations.collect();
            let mut dates = HashMap::new();
            let mut rows = Vec::new();
            let source = store
                .map(TaskStore::tasks)
                .or_else(|| roster.map(|facts| facts.tasks.as_slice()))
                .unwrap_or_default();
            let tasks_by_directory = roster.map(|_| {
                #[cfg(test)]
                crate::idle_redraw_tests::IDLE_TASK_VISITS
                    .set(crate::idle_redraw_tests::IDLE_TASK_VISITS.get() + source.len());
                let mut by_directory = HashMap::<_, Vec<_>>::new();
                for task in source {
                    if let WorkspaceLocationIdentity::Local { directory } = &task.workspace.location
                    {
                        by_directory
                            .entry(directory.as_path())
                            .or_default()
                            .push(task);
                    }
                }
                by_directory
            });
            for location in &locations {
                let members = roster.and_then(|facts| facts.workspace_tasks.get(&location.id));
                let from_roster = members
                    .zip(tasks_by_directory.as_ref())
                    .into_iter()
                    .flat_map(|(members, by_directory)| {
                        location
                            .root
                            .as_deref()
                            .and_then(|root| by_directory.get(root))
                            .into_iter()
                            .flatten()
                            .copied()
                            .filter(|task| members.contains(&task.task_id))
                    });
                let from_sidebar: &[TaskRecord] = location
                    .sidebar
                    .and_then(|_| {
                        shell
                            .work_sidebars
                            .get(&location.id)
                            .map(|sidebar| sidebar.read(cx).tasks())
                    })
                    .unwrap_or_default();
                #[cfg(test)]
                crate::idle_redraw_tests::IDLE_TASK_VISITS
                    .set(crate::idle_redraw_tests::IDLE_TASK_VISITS.get() + from_sidebar.len());
                let candidates = from_roster.chain(from_sidebar.iter()).filter(|task| {
                    !suppressed.contains(&task.task_id)
                        && matches!(&task.workspace.location, WorkspaceLocationIdentity::Local { directory }
                            if location.root.as_ref() == Some(directory))
                });
                rows.extend(spine::task_rows_with_dates(
                    location.id,
                    candidates,
                    &mut dates,
                ));
            }
            *cache = Some(SpineTasks {
                roster_revision: roster.map(|facts| facts.task_revision.clone()),
                #[cfg(test)]
                fixture_roster: roster.map(Arc::downgrade),
                store: store.map(TaskStore::shared_committed_view),
                locations,
                suppressed: suppressed.clone(),
                rows,
            });
        }
        let previous = cache.as_mut().expect("task rows populated");
        // Keep the newest source identities even if a worker-only update
        // published an equivalent task set, so the next frame compares cheaply.
        if previous.store.as_ref().map(|store| store.revision()) != store.map(TaskStore::revision) {
            previous.store = store.map(TaskStore::shared_committed_view);
        }
        previous
            .rows
            .iter()
            .cloned()
            .map(|row| row.with_age(now))
            .collect()
    }

    pub(super) fn note_spine_clock(
        &self,
        now: std::time::SystemTime,
        next_age_change: Option<std::time::Duration>,
        usage_hint: String,
    ) {
        self.spine_age_due
            .set(next_age_change.and_then(|delay| now.checked_add(delay)));
        *self.spine_usage_hint.borrow_mut() = usage_hint;
    }

    pub(super) fn tick(&self, shell: &Shell, cx: &mut App) {
        #[cfg(test)]
        crate::idle_redraw_tests::SPINE_CLOCK_TICKS
            .set(crate::idle_redraw_tests::SPINE_CLOCK_TICKS.get() + 1);
        let age_changed = self
            .spine_age_due
            .get()
            .is_some_and(|due| Shell::spine_now() >= due);
        let limits = &shell.usage_input.plan_limits;
        let usage_changed = !shell.usage_input.limits_unavailable
            && limits.readings().next().is_some()
            && gitterm_core::plan_limits::usage_tooltip(
                limits,
                chrono::Utc::now().timestamp(),
                &chrono::Local,
            ) != *self.spine_usage_hint.borrow();
        if age_changed || usage_changed {
            self.spine.update(cx, |_, cx| cx.notify());
        }
    }
    pub(super) fn task_rail(&self) -> impl IntoElement + use<> {
        self.task_rail
            .clone()
            .cached(gpui::StyleRefinement::default().size_full())
    }
    pub(super) fn spine(&self) -> impl IntoElement + use<> {
        self.spine.clone().cached(
            gpui::StyleRefinement::default()
                .w(px(layout::SPINE_WIDTH + 1.))
                .h_full()
                .flex_none(),
        )
    }
    pub(super) fn session_strip(&self) -> impl IntoElement + use<> {
        self.strip.clone().cached(
            gpui::StyleRefinement::default()
                .w_full()
                .h(px(layout::SESSION_HEIGHT + 1.))
                .flex_none(),
        )
    }
    pub(super) fn workspace_bar(&self) -> impl IntoElement + use<> {
        self.bar.clone().cached(
            gpui::StyleRefinement::default()
                .w_full()
                .h(px(layout::WORKSPACE_BAR_HEIGHT))
                .flex_none(),
        )
    }
}

struct SpineTasks {
    roster_revision: Option<std::sync::Arc<()>>,
    #[cfg(test)]
    fixture_roster: Option<std::sync::Weak<data::RosterFacts>>,
    store: Option<std::sync::Arc<gitterm_core::tasks::TaskStore>>,
    locations: Vec<SpineTaskLocation>,
    suppressed: HashSet<String>,
    rows: Vec<spine::AttentionRow>,
}

#[derive(Clone, PartialEq, Eq)]
struct SpineTaskLocation {
    id: WorkspaceId,
    root: Option<std::path::PathBuf>,
    sidebar: Option<(gpui::EntityId, u64)>,
}

/// Repo-scoped identities and run settings. Resolve at startup/on repo edits,
/// then refresh in the background. Render and run creation share these keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RepoSnapshot {
    pub workspaces: HashMap<WorkspaceId, Vec<ResolvedRepo>>,
    pub homes: HashMap<WorkspaceId, gitterm_core::workspace_config::RepoKey>,
    pub env: HashMap<gitterm_core::workspace_config::RepoKey, HashMap<String, String>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedRepo {
    pub key: Option<gitterm_core::workspace_config::RepoKey>,
    pub name: String,
    pub command: Option<String>,
}
#[derive(Default)]
pub(super) struct ChangedRepoPaths {
    pub aliases: HashSet<String>,
    pub settings: HashSet<gitterm_core::workspace_config::RepoKey>,
}
#[derive(Clone, Debug)]
pub(super) struct RepoCatalogKey(workspace_config::SavedCatalogKey);

impl PartialEq for RepoCatalogKey {
    fn eq(&self, other: &Self) -> bool {
        let a = &self.0;
        let b = &other.0;
        a.source == b.source
            && a.repos == b.repos
            && a.open_ids == b.open_ids
            && (std::sync::Arc::ptr_eq(&a.workspaces, &b.workspaces)
                || a.workspaces.iter().zip(b.workspaces.iter()).all(|(a, b)| {
                    a.dir == b.dir
                        && a.home == b.home
                        && a.repos == b.repos
                        && a.location == b.location
                        && a.remote_session == b.remote_session
                        && a.run_command == b.run_command
                }))
    }
}

impl Eq for RepoCatalogKey {}

impl RepoSnapshot {
    pub(super) fn catalog_key(catalog: &workspace_config::IcedCatalog) -> RepoCatalogKey {
        RepoCatalogKey(catalog.saved_key())
    }
    #[cfg(test)]
    pub(super) fn resolve(catalog: &workspace_config::IcedCatalog) -> Self {
        Self::project(catalog, |dir| {
            crate::typing_redraw_tests::REPO_KEY_RESOLVES
                .set(crate::typing_redraw_tests::REPO_KEY_RESOLVES.get() + 1);
            Some(std::fs::canonicalize(dir).unwrap_or_else(|_| PathBuf::from(dir)))
        })
    }

    pub(super) fn project(
        catalog: &workspace_config::IcedCatalog,
        local: impl FnMut(&str) -> Option<PathBuf>,
    ) -> Self {
        Self::project_rows(catalog, local, None)
    }

    pub(super) fn patch_paths(
        &mut self,
        catalog: &workspace_config::IcedCatalog,
        local: impl FnMut(&str) -> Option<PathBuf>,
        changed: &ChangedRepoPaths,
        active: Option<WorkspaceId>,
    ) -> bool {
        let next = Self::project_rows(catalog, local, Some(changed));
        let redraw = active.is_some_and(|id| {
            next.workspaces
                .get(&id)
                .is_some_and(|rows| self.workspaces.get(&id) != Some(rows))
        });
        for key in &changed.settings {
            self.env.remove(key);
        }
        self.env.extend(next.env);
        for id in next.workspaces.keys() {
            self.homes.remove(id);
        }
        self.workspaces.extend(next.workspaces);
        self.homes.extend(next.homes);
        redraw
    }

    fn project_rows(
        catalog: &workspace_config::IcedCatalog,
        mut local: impl FnMut(&str) -> Option<PathBuf>,
        changed: Option<&ChangedRepoPaths>,
    ) -> Self {
        use gitterm_core::{remote::config::WorkspaceLocationConfig, workspace_config::RepoKey};
        let mut keys = HashMap::new();
        let mut resolve = |dir: &str, location: Option<&WorkspaceLocationConfig>| {
            let machine = match location {
                Some(WorkspaceLocationConfig::RemoteAgent { remote_id, .. }) => {
                    Some(remote_id.clone())
                }
                _ => None,
            };
            keys.entry((machine, dir.to_owned()))
                .or_insert_with(|| RepoKey::from_catalog(dir, location, &mut local))
                .clone()
        };
        let mut result = Self::default();
        let mut repos = HashMap::new();
        // Preserve catalog's first match when aliases have the same key.
        for repo in catalog.repos.iter() {
            let Some(key) = resolve(&repo.dir, repo.location.as_ref()) else {
                continue;
            };
            repos.entry(key.clone()).or_insert(repo);
            if changed.is_none_or(|changes| changes.settings.contains(&key)) {
                result.env.entry(key).or_insert_with(|| repo.env.clone());
            }
        }
        for (workspace, saved) in catalog.open() {
            if saved.is_legacy_remote() {
                continue;
            }
            let paths = saved
                .repos
                .iter()
                .map(String::as_str)
                .chain(saved.repos.is_empty().then(|| saved.home_dir()));
            if let Some(changed) = changed {
                if crate::workspace_config::workspace_remote_id(saved).is_some() {
                    continue;
                }
                let dirty = std::iter::once(saved.home_dir())
                    .chain(paths.clone())
                    .any(|dir| {
                        changed.aliases.contains(dir)
                            || resolve(dir, saved.location.as_ref())
                                .is_some_and(|key| changed.settings.contains(&key))
                    });
                if !dirty {
                    continue;
                }
            }
            let home = resolve(saved.home_dir(), saved.location.as_ref());
            if let Some(key) = &home {
                result.homes.insert(workspace, key.clone());
                if !repos.contains_key(key) {
                    result
                        .env
                        .entry(key.clone())
                        .or_insert_with(|| saved.env.clone());
                }
            }
            let rows = paths
                .map(|dir| {
                    let key = resolve(dir, saved.location.as_ref());
                    let command = key.as_ref().and_then(|key| {
                        repos
                            .get(key)
                            .map(|r| r.run_command.clone())
                            .unwrap_or_else(|| {
                                (Some(key) == home.as_ref())
                                    .then(|| saved.run_command.clone())
                                    .flatten()
                            })
                    });
                    ResolvedRepo {
                        key,
                        name: Path::new(dir)
                            .file_name()
                            .unwrap_or(Path::new(dir).as_os_str())
                            .to_string_lossy()
                            .into_owned(),
                        command,
                    }
                })
                .collect();
            result.workspaces.insert(workspace, rows);
        }
        result
    }
}

#[cfg(test)]
mod repo_tests {
    use super::*;
    use gitterm_core::{
        run::{self, BottomTerminalFact, RunTabAction, RunTabFact},
        workspace_config::{RepoKey, WorkspacesFile},
    };

    #[test]
    fn unpublished_repo_keys_keep_rows_in_catalog_order() {
        let file: WorkspacesFile = serde_json::from_value(serde_json::json!({
            "active_workspace":0,
            "repos":[{"dir":"/fixture/main","run_command":"make run"}],
            "workspaces":[{
                "name":"Fixture","abbrev":"F","dir":"/fixture/alias","color":"blue",
                "repos":["/fixture/alias","/fixture/missing","/fixture/main"],"tabs":[]
            }]
        }))
        .unwrap();
        let catalog = workspace_config::IcedCatalog::from_document(Path::new("/fixture"), file);
        let workspace = catalog.active.unwrap();
        let main = PathBuf::from("/fixture/main");
        let mut snapshot = RepoSnapshot::project(&catalog, |dir| {
            (dir == "/fixture/main").then(|| main.clone())
        });
        let rows = &snapshot.workspaces[&workspace];
        assert_eq!(
            rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            ["alias", "missing", "main"]
        );
        assert_eq!(rows[0].key, None);
        assert_eq!(rows[1].key, None);
        assert_eq!(rows[2].command.as_deref(), Some("make run"));
        let changes = ChangedRepoPaths {
            aliases: HashSet::from(["/fixture/alias".into(), "/fixture/missing".into()]),
            ..Default::default()
        };
        let resolve = |dir: &str| {
            Some(if dir == "/fixture/missing" {
                dir.into()
            } else {
                main.clone()
            })
        };
        assert!(snapshot.patch_paths(&catalog, resolve, &changes, Some(workspace)));
        assert!(!snapshot.patch_paths(&catalog, resolve, &changes, Some(workspace)));
        let rows = &snapshot.workspaces[&workspace];
        assert_eq!(rows[0].name, "alias");
        assert_eq!(rows[0].key, rows[2].key);
        assert_eq!(rows[0].command.as_deref(), Some("make run"));
        assert_eq!(rows[1].key, Some(RepoKey::Local("/fixture/missing".into())));
        let without_alias = |dir: &str| {
            if dir == "/fixture/alias" {
                None
            } else {
                resolve(dir)
            }
        };
        assert!(snapshot.patch_paths(&catalog, without_alias, &changes, Some(workspace)));
        let rows = &snapshot.workspaces[&workspace];
        assert_eq!(rows[0].name, "alias");
        assert_eq!(rows[0].key, None);
        assert_eq!(rows[2].command.as_deref(), Some("make run"));
    }

    #[test]
    fn repo_snapshot_matches_legacy_keys_settings_and_run_actions() {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let repo = root.path().join("repo");
        let other = root.path().join("other");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir(&other).unwrap();
        let alias = root.path().join("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&repo, &alias).unwrap();
        #[cfg(not(unix))]
        std::fs::create_dir(&alias).unwrap();
        let file: WorkspacesFile = serde_json::from_value(serde_json::json!({
            "active_workspace":0,
            "repos":[{"dir":repo,"run_command":"shared run","env":{"SOURCE":"repo"}}],
            "workspaces":[
                {"name":"Local fixture","abbrev":"L","dir":alias,"home":alias,"repos":[alias,other],"run_command":"home run","color":"blue","tabs":[]},
                {"name":"Remote fixture","abbrev":"R","dir":"/remote","repos":["/remote"],"location":{"kind":"remote_agent","remote_id":"fixture-agent","workspace_id":"fixture-workspace","root":"/remote"},"color":"blue","tabs":[]},
                {"name":"Legacy fixture","abbrev":"S","dir":"/legacy","remote_session":{"session_name":"fixture","label":"Fixture","host_name":"fixture.invalid","ssh_target":"fixture.invalid","identity_file":"","remote_dir":"/remote"},"color":"blue","tabs":[]}
            ]
        })).unwrap();
        let catalog = workspace_config::IcedCatalog::from_document(root.path(), file);
        let snapshot = RepoSnapshot::resolve(&catalog);
        for (workspace, saved) in catalog.open() {
            let home = saved.own_home_repo();
            let dirs = if saved.repos.is_empty() {
                vec![saved.home_dir().to_owned()]
            } else {
                saved.repos.clone()
            };
            let old: Vec<_> = dirs
                .iter()
                .filter_map(|dir| {
                    let key = saved.repo_key(dir)?;
                    let command = catalog
                        .repos
                        .iter()
                        .find(|r| r.key() == key)
                        .or_else(|| (home.key() == key).then_some(&home))
                        .and_then(|r| r.run_command.clone());
                    Some((Some(key), command))
                })
                .collect();
            let new: Vec<_> = snapshot
                .workspaces
                .get(&workspace)
                .into_iter()
                .flatten()
                .map(|r| (r.key.clone(), r.command.clone()))
                .collect();
            assert_eq!(new, old);
        }
        let key = snapshot.workspaces[&WorkspaceId::fixture(1)][0]
            .key
            .as_ref()
            .unwrap();
        assert_eq!(key, &RepoKey::local(&alias));
        assert_eq!(snapshot.env.get(key), catalog.repos.first().map(|r| &r.env));
        let facts = |running| {
            vec![BottomTerminalFact {
                run: Some(RunTabFact {
                    repo: key,
                    command: "shared run",
                    detected_url: None,
                }),
                alive: running,
            }]
        };
        assert_eq!(
            run::run_tab_action(facts(true), key, "shared run"),
            RunTabAction::Focus(0)
        );
        assert_eq!(
            run::run_tab_action(facts(false), key, "shared run"),
            RunTabAction::Restart(0)
        );
        assert_eq!(
            run::run_tab_action(facts(true), key, "changed command"),
            RunTabAction::Restart(0)
        );
        #[cfg(unix)]
        {
            std::fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(&other, &alias).unwrap();
            assert_eq!(
                snapshot.workspaces[&WorkspaceId::fixture(1)][0].key,
                Some(RepoKey::local(&repo))
            );
            let refreshed = RepoSnapshot::resolve(&catalog);
            assert_eq!(
                refreshed.workspaces[&WorkspaceId::fixture(1)][0].key,
                Some(RepoKey::local(&other))
            );
        }
    }
}
