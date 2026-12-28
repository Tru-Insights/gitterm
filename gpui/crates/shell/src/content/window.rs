//! Window-owned local content surfaces. The dock owns identities, never native visibility.
use super::{
    Document, Origin,
    client::{self, OwnerAgent, Target},
    host::{
        LocalWebKitHost, NavigationResult, PagePolicy, PageRequest, SnapshotResult, SurfaceHost,
    },
    overlay::*,
};
use crate::local_agent::lifecycle::{self, ActionAvailability};
use gitterm_core::{page_navigation::PageNavigationContext, page_store::PageStore};
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, IntoElement as _, ParentElement as _,
    Styled as _, Subscription, Task, WeakFocusHandle, Window, canvas, div, img,
};
use gpui_component::{Root, WindowExt};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

pub(crate) fn supported(path: &Path) -> bool {
    path.file_name().is_some()
        && (cfg!(feature = "excalidraw") || path.extension().is_none_or(|e| e != "excalidraw"))
}

// Test-platform windows have no AppKit handle. Exercise the same coordinator
// with a host that completes navigation through the normal result queue.
struct WindowHost {
    native: Option<LocalWebKitHost>,
    navigation: Vec<NavigationResult>,
    /// A remote Page's link policy, shared with its WebKit delegate.
    page: Option<Rc<RefCell<PagePolicy>>>,
}
impl WindowHost {
    /// `page` is a remote Page's policy (its store is fixed); `None` is a local document.
    fn new(window: &Window, page: Option<Rc<RefCell<PagePolicy>>>) -> Result<Self, String> {
        #[cfg(test)]
        {
            let _ = window;
            Ok(Self {
                native: None,
                navigation: vec![],
                page,
            })
        }
        #[cfg(not(test))]
        {
            Ok(Self {
                native: Some(LocalWebKitHost::new(window, page.clone())?),
                navigation: vec![],
                page,
            })
        }
    }
    fn navigation(&mut self) -> Vec<NavigationResult> {
        if let Some(host) = &mut self.native {
            host.drain_navigation()
        } else {
            std::mem::take(&mut self.navigation)
        }
    }
    fn snapshots(&mut self) -> Vec<SnapshotResult> {
        self.native
            .as_mut()
            .map(|h| h.drain_snapshots())
            .unwrap_or_default()
    }
}
impl SurfaceHost for WindowHost {
    fn load(&mut self, ticket: LoadTicket, document: &Document) -> Result<(), String> {
        if let Some(host) = &mut self.native {
            host.load(ticket, document)
        } else {
            self.navigation.push((ticket, Ok(())));
            Ok(())
        }
    }
    fn show(&mut self, geometry: Geometry) -> Result<(), String> {
        self.native
            .as_mut()
            .map(|h| h.show(geometry))
            .unwrap_or(Ok(()))
    }
    fn hide(&mut self) {
        if let Some(h) = &mut self.native {
            h.hide();
        }
    }
    fn clear(&mut self) {
        if let Some(h) = &mut self.native {
            h.clear();
        }
        self.navigation.clear();
    }
    fn snapshot(&mut self, ticket: SnapshotTicket) -> Result<(), String> {
        self.native
            .as_mut()
            .map(|h| h.snapshot(ticket))
            .unwrap_or(Ok(()))
    }
}
#[derive(Clone)]
enum Source {
    Remote {
        connection: crate::remote_client::source::RemoteSource,
        root: PathBuf,
        relative: PathBuf,
    },
    Prepared,
    Local {
        root: PathBuf,
        relative: PathBuf,
        fetch: Option<LocalFetch>,
    },
    Page {
        url: String,
        store: PageStore,
        origin: Origin,
    },
}
/// What a Page's links need to pick a store: GitHub owner -> login, and the
/// Linear workspaces known from cached issues (Iced `page_navigation_context`).
#[derive(Clone, Debug, Default)]
pub(crate) struct PageRoutes {
    pub github_accounts: BTreeMap<String, String>,
    pub linear_workspaces: BTreeSet<String>,
}
pub(crate) enum BrowserContent {
    Rendered {
        document: std::sync::Arc<Document>,
        local: bool,
    },
    Original(Target),
}

type LocalFetch = Result<Target, String>;

struct Entry {
    source: Source,
    dark: Option<bool>,
    read_generation: u64,
    checked_connection: Option<u64>,
    read: Option<Task<()>>,
    stale: Option<String>,
    viewer: RetainedViewer<WindowHost>,
    covers: [Option<CoverId>; 3],
}
/// One inventory per window, including inactive workspaces. Covers are reconciled
/// before native callbacks and in pane prepaint, before any popup is painted.
pub(crate) struct ContentRequest {
    pub remote: Option<crate::remote_client::source::RemoteSource>,
    pub local: Option<LocalFetch>,
    pub root: PathBuf,
    pub relative: PathBuf,
    pub workspace: u64,
    pub pane: u64,
    pub dark: bool,
}
pub struct ContentWindow {
    entries: HashMap<String, Entry>,
    next_read: u64,
    source_watch: Option<Task<()>>,
    pub(super) visits: super::session::ViewerVisits,
    pub selected: Option<String>,
    covered: [bool; 3],
    pub picker: bool,
    pub(crate) close_requested: bool,
    pub resizing: bool,
    prior_focus: Option<WeakFocusHandle>,
    fallback_focus: FocusHandle,
    focus_scope: Option<FocusHandle>,
    _clock: Task<()>,
    _popups: Subscription,
}
impl ContentWindow {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let clock = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(30))
                    .await;
                if this
                    .update_in(cx, |this, window, cx| {
                        if this.entries.is_empty() {
                            return;
                        }
                        this.sync_covers(window, cx);
                        let mut changed = this.pump_page_requests(window, cx);
                        for entry in this.entries.values_mut() {
                            let before = entry.viewer.state();
                            if let Some(host) = &mut entry.viewer.host_mut().native {
                                if host.take_close_requested() {
                                    this.close_requested = true;
                                    changed = true;
                                }
                                for url in host.drain_external() {
                                    cx.open_url(&url);
                                }
                            }
                            for (ticket, result) in entry.viewer.host_mut().navigation() {
                                changed |= entry.viewer.complete_navigation(&ticket, result);
                            }
                            for (ticket, result) in entry.viewer.host_mut().snapshots() {
                                changed |=
                                    entry
                                        .viewer
                                        .complete_snapshot(&ticket, result, Instant::now());
                            }
                            entry.viewer.tick(Instant::now());
                            changed |= before != entry.viewer.state();
                        }
                        if changed {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        // Registration mutates GlobalState and delivers an effect before the
        // next paint, even if the shell/pane render is cached. Token destruction
        // does not notify, so the clock also reconciles final popup closure.
        let popups = cx.observe_global_in::<gpui::base::GlobalState>(window, |this, window, cx| {
            this.sync_covers(window, cx);
        });
        Self {
            entries: HashMap::new(),
            next_read: 0,
            source_watch: None,
            visits: Default::default(),
            selected: None,
            covered: [false; 3],
            picker: false,
            close_requested: false,
            resizing: false,
            prior_focus: None,
            fallback_focus: cx.focus_handle(),
            focus_scope: None,
            _clock: clock,
            _popups: popups,
        }
    }
    /// Whether `workspace` shows a file or Page over its sessions.
    pub(crate) fn shows_viewer(&self, workspace: crate::WorkspaceId) -> bool {
        self.visits.contains_key(&workspace)
    }

    pub(crate) fn open(
        &mut self,
        id: String,
        request: ContentRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ContentRequest {
            remote,
            local,
            root,
            relative,
            workspace,
            pane,
            dark,
        } = request;
        let path = root.join(&relative);
        let origin = Origin {
            workspace,
            pane,
            source: path.clone(),
        };
        let source = match &remote {
            Some(connection) => Source::Remote {
                connection: connection.clone(),
                root: root.clone(),
                relative: relative.clone(),
            },
            None => Source::Local {
                root: root.clone(),
                relative: relative.clone(),
                fetch: local.clone(),
            },
        };
        let entry = self.entries.entry(id.clone()).or_insert_with(|| {
            let mut host_error = None;
            let host = WindowHost::new(window, None).unwrap_or_else(|error| {
                host_error = Some(error);
                WindowHost {
                    native: None,
                    navigation: vec![],
                    page: None,
                }
            });
            let mut viewer = RetainedViewer::new(host);
            let ticket = viewer.begin_content(origin.clone());
            if let Some(error) = host_error {
                viewer.complete_content(&ticket, Err(error));
            }
            Entry {
                source: source.clone(),
                dark: None,
                read_generation: 0,
                checked_connection: None,
                read: None,
                stale: None,
                viewer,
                covers: [None; 3],
            }
        });
        if entry.viewer.error().is_some() && entry.viewer.host().native.is_none() {
            cx.notify();
            return;
        }
        entry.source = source;
        self.read(&id, origin, dark, cx);
        if self.selected.as_deref() == Some(&id) {
            self.source_watch = None;
            self.watch_selected(&id, cx);
        }
        self.apply_covers(window, cx);
    }

    fn read(&mut self, id: &str, origin: Origin, dark: bool, cx: &mut Context<Self>) {
        let signature = self
            .entries
            .get(id)
            .filter(|entry| entry.dark == Some(dark) && entry.viewer.origin() == Some(&origin))
            .and_then(|entry| entry.viewer.document()?.signature);
        let availability = self.availability(id, cx);
        let entry = self.entries.get_mut(id).expect("file viewer");
        if let Some(reason) = availability
            .as_ref()
            .and_then(|state| state.reason.as_deref())
        {
            entry.read = None;
            entry.read_generation = 0;
            entry.checked_connection = None;
            if entry.viewer.retained_document().is_some() {
                entry.stale = Some(reason.into());
            } else {
                let ticket = entry.viewer.begin_content(origin);
                entry.viewer.complete_content(&ticket, Err(reason.into()));
            }
            cx.notify();
            return;
        }
        let (remote, local, root, relative) = match &entry.source {
            Source::Local {
                root,
                relative,
                fetch,
            } => (None, fetch.clone(), root.clone(), relative.clone()),
            Source::Remote {
                connection,
                root,
                relative,
            } => (
                Some(connection.clone()),
                None,
                root.clone(),
                relative.clone(),
            ),
            _ => return,
        };
        let path = root.join(&relative);
        self.next_read += 1;
        let generation = self.next_read;
        entry.read_generation = generation;
        entry.checked_connection = availability.map(|state| state.generation);
        let look = super::TextLook::current(cx);
        let runtime = cx
            .try_global::<lifecycle::HealthHub>()
            .map(|health| health.owner_transport().0);
        let owner = local.as_ref().map(|_| OwnerAgent::for_app(cx));
        let id = id.to_owned();
        entry.read = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let signature = signature.and_then(super::request_signature);
                let is_local = remote.is_none();
                #[cfg(test)]
                if runtime.is_none() && local.is_none() {
                    return cx
                        .background_executor()
                        .spawn(async move {
                            match remote {
                                Some(source) => {
                                    Document::remote_file(&source, &path, dark, look).map(Some)
                                }
                                None => {
                                    let current =
                                        gitterm_core::content::file_version_signature(&path)
                                            .and_then(super::request_signature);
                                    if current.is_some() && current == signature {
                                        return Ok(None);
                                    }
                                    Document::local_file_with_look(&root, &relative, dark, look)
                                        .map(Some)
                                }
                            }
                        })
                        .await;
                }
                let runtime = runtime.ok_or("The GitTerm agent runtime is unavailable.")?;
                let input = path.clone();
                let content = client::run(&runtime, async move {
                    match remote {
                        Some(source) => client::read_remote(&source, &input, signature).await,
                        None => {
                            let target = local.ok_or("This file has no workspace grant.")??;
                            let owner = owner.ok_or("The GitTerm agent is unavailable.")??;
                            target
                                .read(&owner.connect().await?, &input, signature)
                                .await
                        }
                    }
                })
                .await?;
                if content.unchanged {
                    return Ok(None);
                }
                cx.background_executor()
                    .spawn(async move {
                        Document::from_agent(&path, content, is_local, dark, look).map(Some)
                    })
                    .await
            }
            .await;
            _ = this.update(cx, |this, cx| {
                let Some(entry) = this
                    .entries
                    .get_mut(&id)
                    .filter(|entry| entry.read_generation == generation)
                else {
                    return;
                };
                entry.read = None;
                match result {
                    Ok(Some(document)) => {
                        entry.dark = Some(dark);
                        entry.stale = None;
                        let ticket = entry.viewer.begin_content(origin);
                        entry.viewer.complete_content(&ticket, Ok(document));
                        cx.notify();
                    }
                    Ok(None) => {
                        if entry.stale.take().is_some() {
                            cx.notify();
                        }
                    }
                    Err(error) if entry.viewer.document().is_some() => {
                        if entry.stale.as_ref() != Some(&error) {
                            entry.stale = Some(error);
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        let ticket = entry.viewer.begin_content(origin);
                        entry.viewer.complete_content(&ticket, Err(error));
                        cx.notify();
                    }
                }
            });
        }));
    }
    /// A dedicated read-only document prepared off-thread, with the same cover,
    /// geometry and stale-completion handling as ordinary Viewer content.
    pub(crate) fn open_prepared(
        &mut self,
        id: String,
        origin: Origin,
        prepare: impl std::future::Future<Output = Result<Document, String>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_requested = false;
        let keep = self
            .entries
            .get(&id)
            .and_then(|entry| entry.viewer.origin())
            .is_some_and(|held| held.workspace == origin.workspace && held.pane == origin.pane);
        let mut failed = None;
        if !keep {
            self.close(&id);
            let host = WindowHost::new(window, None).unwrap_or_else(|error| {
                failed = Some(error);
                WindowHost {
                    native: None,
                    navigation: vec![],
                    page: None,
                }
            });
            let mut viewer = RetainedViewer::new(host);
            viewer.begin_content(origin.clone());
            self.entries.insert(
                id.clone(),
                Entry {
                    dark: None,
                    read_generation: 0,
                    checked_connection: None,
                    read: None,
                    stale: None,
                    source: Source::Prepared,
                    viewer,
                    covers: [None; 3],
                },
            );
        }
        self.next_read += 1;
        let generation = self.next_read;
        let entry = self.entries.get_mut(&id).expect("prepared entry");
        entry.read_generation = generation;
        let key = id.clone();
        entry.read = Some(cx.spawn(async move |this, cx| {
            let result = match failed {
                Some(error) => Err(error),
                None => prepare.await,
            };
            _ = this.update(cx, |this, cx| {
                let outage = this.availability(&key, cx).and_then(|state| state.reason);
                let Some(entry) = this
                    .entries
                    .get_mut(&key)
                    .filter(|entry| entry.read_generation == generation)
                else {
                    return;
                };
                entry.read = None;
                match result {
                    Err(error) if entry.viewer.document().is_some() => {
                        let stale = Some(outage.map_or(error, |reason| reason.to_string()));
                        if entry.stale != stale {
                            entry.stale = stale;
                            cx.notify();
                        }
                    }
                    result => {
                        entry.stale = result
                            .as_ref()
                            .ok()
                            .and(outage)
                            .map(|reason| reason.to_string());
                        let ticket = entry.viewer.begin_content(origin);
                        if entry.viewer.complete_content(&ticket, result) {
                            cx.notify();
                        }
                    }
                }
            });
        }));
        self.apply_covers(window, cx);
        cx.notify();
    }

    /// Load `url` in the Page entry `id`. The same store reuses its surface;
    /// another store rebuilds it, since a WebKit view's store is fixed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_page(
        &mut self,
        id: String,
        url: String,
        store: PageStore,
        routes: PageRoutes,
        origin: Origin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = PageNavigationContext {
            url: url.clone(),
            store: store.clone(),
            github_accounts: routes.github_accounts,
            linear_workspaces: routes.linear_workspaces,
        };
        let reused = match self.entries.get(&id) {
            Some(Entry {
                dark: None,
                read_generation: 0,
                checked_connection: None,
                read: None,
                stale: None,
                source: Source::Page { store: current, .. },
                viewer,
                ..
            }) if *current == store => viewer.host().page.clone(),
            _ => None,
        };
        let mut failed = None;
        if let Some(policy) = reused {
            // A fresh origin and routes; effects of the page being left are stale.
            let mut policy = policy.borrow_mut();
            policy.context = context;
            policy.drain();
        } else {
            if let Some(mut old) = self.entries.remove(&id) {
                old.viewer.clear();
            }
            let policy = Rc::new(RefCell::new(PagePolicy::new(context)));
            let host = WindowHost::new(window, Some(policy.clone())).unwrap_or_else(|error| {
                // Keep a normal failed entry so host failure remains inline.
                failed = Some(error);
                WindowHost {
                    native: None,
                    navigation: vec![],
                    page: Some(policy),
                }
            });
            self.entries.insert(
                id.clone(),
                Entry {
                    dark: None,
                    read_generation: 0,
                    checked_connection: None,
                    read: None,
                    stale: None,
                    source: Source::Page {
                        url: url.clone(),
                        store: store.clone(),
                        origin: origin.clone(),
                    },
                    viewer: RetainedViewer::new(host),
                    covers: [None; 3],
                },
            );
        }
        let entry = self.entries.get_mut(&id).expect("Page entry inserted");
        let document = match failed {
            Some(error) => Err(error),
            None => Document::page(&url),
        };
        entry.source = Source::Page {
            url,
            store,
            origin: origin.clone(),
        };
        let ticket = entry.viewer.begin_content(origin);
        entry.viewer.complete_content(&ticket, document);
        cx.notify();
        self.apply_covers(window, cx);
    }
    /// Apply what Page navigations queued: browser opens, the URL a Page now
    /// shows, and reopens in another store. A Page that is no longer visited
    /// drops its reopen, as Iced drops a stale Page generation.
    fn pump_page_requests(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        let mut reopen = Vec::new();
        for (id, entry) in &mut self.entries {
            let Some(policy) = entry.viewer.host_mut().page.clone() else {
                continue;
            };
            let requests = policy.borrow_mut().drain();
            for request in requests {
                match request {
                    PageRequest::External(url) => cx.open_url(&url),
                    PageRequest::Navigated(next) => {
                        if let Source::Page { url, .. } = &mut entry.source
                            && *url != next
                        {
                            *url = next;
                            changed = true;
                        }
                    }
                    PageRequest::Reopen(url, store) => {
                        let visited = self.visits.values().any(|visit| visit.pane == *id);
                        if let Source::Page { origin, .. } = &entry.source
                            && visited
                        {
                            let routes = {
                                let policy = policy.borrow();
                                PageRoutes {
                                    github_accounts: policy.context.github_accounts.clone(),
                                    linear_workspaces: policy.context.linear_workspaces.clone(),
                                }
                            };
                            let origin = Origin {
                                source: url.clone().into(),
                                ..origin.clone()
                            };
                            reopen.push((id.clone(), url, store, routes, origin));
                        }
                    }
                }
            }
        }
        for (id, url, store, routes, origin) in reopen {
            self.open_page(id, url, store, routes, origin, window, cx);
            changed = true;
        }
        changed
    }
    /// Run a Page navigation through the entry's policy as its WebKit delegate
    /// would, then apply the effects. Returns whether WebKit would load it.
    #[cfg(test)]
    pub(crate) fn simulate_page_navigation(
        &mut self,
        id: &str,
        url: &str,
        new_window: bool,
        main_frame: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let policy = self.entries[id].viewer.host().page.clone().expect("a Page");
        let allowed = policy
            .borrow_mut()
            .decide(Some(url), new_window, main_frame);
        self.pump_page_requests(window, cx);
        allowed
    }
    /// The policy behind entry `id`, to tell reuse from rebuild; holding it
    /// keeps its address from being reused.
    #[cfg(test)]
    pub(crate) fn page_policy(&self, id: &str) -> Option<Rc<RefCell<PagePolicy>>> {
        self.entries.get(id)?.viewer.host().page.clone()
    }
    pub(crate) fn displayed_text(&self, root: &Path, relative: &Path) -> Option<&str> {
        let entry = self.entries.get(self.selected.as_deref()?)?;
        match &entry.source {
            Source::Local {
                root: entry_root,
                relative: entry_relative,
                ..
            }
            | Source::Remote {
                root: entry_root,
                relative: entry_relative,
                ..
            } if entry_root == root && entry_relative == relative => {
                entry.viewer.document().map(|doc| doc.text.as_str())
            }
            _ => None,
        }
    }
    #[cfg(test)]
    pub(crate) fn document(&self, id: &str) -> Option<&Document> {
        let viewer = &self.entries.get(id)?.viewer;
        (viewer.state() != State::Loading)
            .then(|| viewer.document())
            .flatten()
    }
    #[cfg(test)]
    pub(crate) fn failure(&self, id: &str) -> Option<&str> {
        let entry = self.entries.get(id)?;
        entry.stale.as_deref().or_else(|| entry.viewer.error())
    }
    pub(crate) fn source(&self, id: &str) -> Option<(PathBuf, PathBuf)> {
        match &self.entries.get(id)?.source {
            Source::Local { root, relative, .. } | Source::Remote { root, relative, .. } => {
                Some((root.clone(), relative.clone()))
            }
            Source::Page { .. } | Source::Prepared => None,
        }
    }
    pub(crate) fn browser_content(
        &self,
        root: &Path,
        relative: &Path,
    ) -> Result<BrowserContent, String> {
        let entry = self
            .selected
            .as_ref()
            .and_then(|id| self.entries.get(id))
            .ok_or("Preview is not loaded")?;
        match &entry.source {
            Source::Local {
                root: shown_root,
                relative: shown_file,
                fetch,
            } if shown_root == root && shown_file == relative => {
                if let Some(document) = entry.viewer.retained_document() {
                    return Ok(BrowserContent::Rendered {
                        document,
                        local: true,
                    });
                }
                let target = fetch.clone().ok_or("This file has no workspace grant.")??;
                Ok(BrowserContent::Original(target))
            }
            Source::Remote {
                root: shown_root,
                relative: shown_file,
                ..
            } if shown_root == root && shown_file == relative => entry
                .viewer
                .retained_document()
                .map(|document| BrowserContent::Rendered {
                    document,
                    local: false,
                })
                .ok_or_else(|| "Remote preview is not loaded".into()),
            _ => Err("Preview is not loaded".into()),
        }
    }

    /// The URL and login store a Page entry was asked to show.
    pub(crate) fn page(&self, id: &str) -> Option<(&str, &PageStore)> {
        match &self.entries.get(id)?.source {
            Source::Page { url, store, .. } => Some((url, store)),
            Source::Local { .. } | Source::Remote { .. } | Source::Prepared => None,
        }
    }
    /// Whether the workspace's viewer cover currently shows this pane.
    pub(crate) fn is_visiting(&self, workspace: crate::WorkspaceId, pane: &str) -> bool {
        self.visits
            .get(&workspace)
            .is_some_and(|visit| visit.pane == pane)
    }
    pub(crate) fn refresh_file_theme(
        &mut self,
        dark: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let requests: Vec<_> = self
            .entries
            .iter_mut()
            .filter_map(|(id, entry)| {
                let (root, relative, remote, local) = match &entry.source {
                    Source::Local {
                        root,
                        relative,
                        fetch,
                    } => (root.clone(), relative.clone(), None, fetch.clone()),
                    Source::Remote {
                        root,
                        relative,
                        connection,
                    } => (
                        root.clone(),
                        relative.clone(),
                        Some(connection.clone()),
                        None,
                    ),
                    _ => return None,
                };
                // The file is unchanged, so make `open` render it again.
                entry.dark = None;
                let origin = entry.viewer.origin()?;
                Some((
                    id.clone(),
                    ContentRequest {
                        root,
                        relative,
                        remote,
                        local,
                        workspace: origin.workspace,
                        pane: origin.pane,
                        dark,
                    },
                ))
            })
            .collect();
        for (id, request) in requests {
            self.open(id, request, window, cx);
        }
    }

    pub fn close(&mut self, id: &str) {
        self.visits.retain(|_, visit| visit.pane != id);
        if let Some(mut entry) = self.entries.remove(id) {
            entry.viewer.clear();
        }
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
            self.source_watch = None;
        }
    }
    pub fn set_focus_target(&mut self, scope: FocusHandle, pane: FocusHandle) {
        self.focus_scope = Some(scope);
        self.fallback_focus = pane;
    }
    pub fn select(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        if self.selected == id {
            return;
        }
        if let Some(previous) = self
            .selected
            .as_ref()
            .and_then(|previous| self.entries.get_mut(previous))
        {
            if previous.viewer.retained_document().is_some() && previous.read.take().is_some() {
                previous.read_generation = 0;
                previous.checked_connection = None;
            }
            previous.viewer.select(false, None);
        }
        self.source_watch = None;
        self.selected = id;
        if let Some(id) = self.selected.clone() {
            self.watch_selected(&id, cx);
        }
    }

    fn availability(&self, id: &str, cx: &App) -> Option<ActionAvailability> {
        match &self.entries.get(id)?.source {
            Source::Remote { connection, .. } => Some(connection.content.as_ref()?.availability()),
            Source::Local { .. } | Source::Prepared => lifecycle::action_availability(cx),
            Source::Page { .. } => None,
        }
    }

    pub(crate) fn action_reason(&self, id: &str, cx: &App) -> Option<std::sync::Arc<str>> {
        self.availability(id, cx).and_then(|state| state.reason)
    }

    fn watch_selected(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(id) else {
            return;
        };
        let (health, mut states) = match &entry.source {
            Source::Local { .. } | Source::Prepared => {
                let Some((health, states)) = lifecycle::action_watch(cx) else {
                    return;
                };
                (Some(health), states)
            }
            Source::Remote { connection, .. } => {
                let Some(content) = &connection.content else {
                    return;
                };
                (None, content.watch_availability())
            }
            Source::Page { .. } => return,
        };
        let initial = states.borrow_and_update().clone();
        self.connection_changed(id, initial, cx);
        let id = id.to_owned();
        self.source_watch = Some(cx.spawn(async move |this, cx| {
            let _health = health;
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().clone();
                if this
                    .update(cx, |this, cx| {
                        if this.selected.as_deref() == Some(&id) {
                            this.connection_changed(&id, state, cx);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn connection_changed(&mut self, id: &str, state: ActionAvailability, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        if matches!(entry.source, Source::Prepared) {
            if let Some(reason) = state.reason {
                entry.checked_connection = None;
                if entry.viewer.retained_document().is_some() {
                    entry.stale = Some(reason.to_string());
                }
            } else if entry.checked_connection.replace(state.generation).is_none() {
                entry.stale = None;
            }
            return;
        }
        if let Some(reason) = state.reason {
            if entry.viewer.retained_document().is_some() {
                if entry.read.take().is_some() {
                    entry.read_generation = 0;
                }
                entry.checked_connection = None;
                if entry.stale.as_deref() != Some(&reason) {
                    entry.stale = Some(reason.to_string());
                    cx.notify();
                }
            }
            return;
        }
        if entry.checked_connection == Some(state.generation) {
            return;
        }
        entry.checked_connection = Some(state.generation);
        if entry.read.is_some() {
            return;
        }
        let (root, relative) = match &entry.source {
            Source::Local { root, relative, .. } | Source::Remote { root, relative, .. } => {
                (root, relative)
            }
            _ => return,
        };
        let Some(mut origin) = entry.viewer.origin().cloned() else {
            return;
        };
        // Revalidation changes the read-only surface, never the external editor's buffer.
        origin.source = root.join(relative);
        self.read(
            id,
            origin,
            gpui_component::Theme::global(cx).mode.is_dark(),
            cx,
        );
    }

    /// A menu, dialog, picker or drag is over native content.
    pub fn covered(&self) -> bool {
        self.covered.iter().any(|covered| *covered)
    }
    pub fn sync_covers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let modal = self.picker
            || (window.root::<Root>().flatten().is_some()
                && (window.has_active_dialog(cx) || window.has_active_sheet(cx)));
        let popup = gpui::base::GlobalState::is_in_deferred_context(cx);
        let motion = self.resizing || cx.has_active_drag();
        let next = [modal, popup, motion];
        if next == self.covered {
            return;
        }
        if !self.covered.iter().any(|x| *x) && next.iter().any(|x| *x) {
            self.prior_focus = window.focused(cx).map(|f| f.downgrade());
        }
        self.covered = next;
        self.apply_covers(window, cx);
        cx.notify();
    }
    fn apply_covers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut restore = false;
        for entry in self.entries.values_mut() {
            // Open new covers before removing old ones: menu -> dialog never flashes native content.
            for (index, kind) in [Cover::Modal, Cover::Menu, Cover::DockMotion]
                .into_iter()
                .enumerate()
            {
                if self.covered[index] && entry.covers[index].is_none() {
                    entry.covers[index] = Some(entry.viewer.open_cover(kind, Instant::now()));
                }
            }
            for index in 0..3 {
                if !self.covered[index]
                    && let Some(cover) = entry.covers[index].take()
                {
                    // Wait for fresh prepaint geometry before restoring a native surface.
                    entry.viewer.close_cover(cover, None);
                    restore = true;
                }
            }
        }
        if restore && !self.covered.iter().any(|x| *x) {
            if let Some(focus) = self
                .prior_focus
                .take()
                .and_then(|f| f.upgrade())
                .filter(|focus| {
                    self.focus_scope
                        .as_ref()
                        .is_none_or(|scope| scope.contains(focus, window))
                })
            {
                focus.focus(window, cx);
            } else {
                self.fallback_focus.focus(window, cx);
            }
        }
    }
    pub fn body(entity: &Entity<Self>, id: &str, cx: &App) -> AnyElement {
        let this = entity.read(cx);
        let Some(entry) = this.entries.get(id) else {
            return div().child("Content closed").into_any_element();
        };
        let image = entry.viewer.snapshot_image().cloned();
        let message = entry.viewer.error().map(str::to_owned).or_else(|| {
            (entry.viewer.state() == State::Loading).then(|| "Loading content…".into())
        });
        let surface = div()
            .relative()
            .flex_1()
            .overflow_hidden()
            .children(image.map(|image| img(image).size_full().absolute()))
            .children(message.map(|text| div().p_3().child(text)));
        // The offscreen renderer has no WebKit surface. Paint the retained
        // plain text into its fixture frame so the output shows the file.
        #[cfg(test)]
        let surface = surface.children(cx.try_global::<tests::RenderFileText>().and_then(|_| {
            let document = entry.viewer.document()?;
            Some(
                div()
                    .p_3()
                    .font_family("Menlo")
                    .child(document.text.clone()),
            )
        }));
        let id = id.to_owned();
        let entity = entity.clone();
        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .children(entry.stale.as_ref().map(|text| {
                div()
                    .p_2()
                    .child(format!("Showing the last loaded version. {text}"))
            }))
            .child(
                surface.child(
                    canvas(
                        move |bounds, window, cx| {
                            entity.update(cx, |this, cx| {
                                this.sync_covers(window, cx);
                                if let Some(entry) = this.entries.get_mut(&id) {
                                    let geometry = Geometry {
                                        x: f64::from(bounds.origin.x),
                                        y: f64::from(bounds.origin.y),
                                        width: f64::from(bounds.size.width),
                                        height: f64::from(bounds.size.height),
                                        scale: window.scale_factor() as f64,
                                    };
                                    entry.viewer.select(
                                        this.selected.as_ref() == Some(&id),
                                        Some(geometry),
                                    );
                                }
                            });
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, IntoElement, Render, TestAppContext};

    pub(super) struct RenderFileText;
    impl gpui::Global for RenderFileText {}

    #[::core::prelude::v1::test]
    #[ignore = "exports light and dark Viewer frames using offscreen Metal"]
    fn render_retained_viewer_offscreen() {
        use crate::{
            Shell, WorkspaceOwner, data, owner::FileOpen, preview, theme, workspace_config,
        };
        use gpui::{HeadlessAppContext, px, size};
        use std::sync::Arc;

        let output = PathBuf::from(std::env::var_os("GITTERM_STAGE8_VIEWER_RENDER_DIR").unwrap());
        std::fs::create_dir_all(&output).unwrap();
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let source = root.path().join("source");
        let work = root.path().join("work");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&work).unwrap();
        std::fs::write(
            work.join("notes.txt"),
            "Notes kept from the previous connection.",
        )
        .unwrap();
        std::fs::write(source.join("workspaces.json"), serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{"workspace_uid": "viewer-fixture", "name": "Workspace", "abbrev": "W", "color": "blue", "dir": work, "tabs": []}]
        }).to_string()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (theme_name, dark) in [("light", false), ("dark", true)] {
            let mut cx = HeadlessAppContext::with_platform(
                Arc::new(gpui_apple::AppleTextSystem::new()),
                Arc::new(()),
                || {
                    Ok(Some(Box::new(
                        gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
                    )))
                },
            );
            cx.update(gpui_component::init);
            cx.update(|cx| {
                theme::apply(dark, None, cx);
                cx.set_global(RenderFileText);
            });
            let mut store = preview::tests::guarded_store(&root.path().join(theme_name));
            let model = workspace_config::load_iced_workspaces_from(&mut store, &source);
            let layout = store.guard.as_ref().unwrap().preview().layout();
            let window = cx
                .open_window(size(px(1100.), px(540.)), |window, cx| {
                    let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
                    cx.new(|cx| {
                        let mut shell = Shell::with_owner(
                            Rc::new(data::LocalData(owner.clone())),
                            owner,
                            &layout,
                            true,
                            window,
                            cx,
                        )
                        .unwrap();
                        let workspace = shell.active_workspace(cx).unwrap();
                        shell.open_file_viewer(
                            &FileOpen {
                                workspace,
                                path: work.join("notes.txt"),
                                changed: None,
                                from_files: true,
                            },
                            window,
                            cx,
                        );
                        let health = lifecycle::HealthFixture::install(&runtime, cx);
                        health.stopped(cx);
                        shell.content.update(cx, |viewer, cx| {
                            let id = viewer.selected.clone().unwrap();
                            let entry = viewer.entries.get_mut(&id).unwrap();
                            entry.read = None;
                            entry.read_generation = 0;
                            let origin = entry.viewer.origin().unwrap().clone();
                            let ticket = entry.viewer.begin_content(origin);
                            assert!(entry.viewer.complete_content(
                                &ticket,
                                Document::local_file(&work, Path::new("notes.txt"), dark),
                            ));
                            for (ticket, result) in entry.viewer.host_mut().navigation() {
                                entry.viewer.complete_navigation(&ticket, result);
                            }
                            viewer.watch_selected(&id, cx);
                            assert!(viewer.failure(&id).is_some());
                            assert_eq!(
                                viewer.document(&id).unwrap().text.trim(),
                                "Notes kept from the previous connection."
                            );
                        });
                        shell
                    })
                })
                .unwrap();
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.capture_screenshot(window.into())
                .unwrap()
                .save(output.join(format!("{theme_name}-viewer-offline.png")))
                .unwrap();
        }
    }
    #[::core::prelude::v1::test]
    fn retained_extensions_keep_feature_gate() {
        for path in ["a.md", "a.html", "a.htm", "A.MD", "A.HTML"] {
            assert!(supported(Path::new(path)));
        }
        for path in ["a.rs", "a.txt", "a.png", "README", "a.md.txt"] {
            assert!(supported(Path::new(path)));
        }
        assert_eq!(
            supported(Path::new("a.excalidraw")),
            cfg!(feature = "excalidraw")
        );
    }

    #[gpui::test]
    fn copy_snapshot_uses_selected_entry_when_workspaces_share_a_file(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let root = tempfile::tempdir().unwrap();
        let (view, cx) =
            cx.add_window_view(|window, cx| TestView(cx.new(|cx| ContentWindow::new(window, cx))));
        let content = view.read_with(cx, |view, _| view.0.clone());
        content.update(cx, |content, cx| {
            for (id, workspace, text) in [
                ("first", 1, "first snapshot"),
                ("second", 2, "second snapshot"),
            ] {
                std::fs::write(root.path().join("shared.txt"), text).unwrap();
                let mut viewer = RetainedViewer::new(WindowHost {
                    native: None,
                    navigation: vec![],
                    page: None,
                });
                let ticket = viewer.begin_content(Origin {
                    workspace,
                    pane: workspace,
                    source: root.path().join("shared.txt"),
                });
                viewer.complete_content(
                    &ticket,
                    Document::local_file(root.path(), Path::new("shared.txt"), true),
                );
                content.entries.insert(
                    id.into(),
                    Entry {
                        dark: None,
                        read_generation: 0,
                        checked_connection: None,
                        read: None,
                        stale: None,
                        source: Source::Local {
                            root: root.path().to_owned(),
                            relative: "shared.txt".into(),
                            fetch: None,
                        },
                        viewer,
                        covers: [None; 3],
                    },
                );
            }
            for (id, expected) in [("first", "first snapshot"), ("second", "second snapshot")] {
                content.select(Some(id.into()), cx);
                assert_eq!(
                    content.displayed_text(root.path(), Path::new("shared.txt")),
                    Some(expected)
                );
            }
            content.select(None, cx);
            assert_eq!(
                content.displayed_text(root.path(), Path::new("shared.txt")),
                None
            );
        });
    }

    #[gpui::test]
    fn first_load_survives_selecting_another_file_or_leaving_the_tab(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) =
            cx.add_window_view(|window, cx| TestView(cx.new(|cx| ContentWindow::new(window, cx))));
        let content = view.read_with(cx, |view, _| view.0.clone());
        let origin = |pane| Origin {
            workspace: 1,
            pane,
            source: "sample.txt".into(),
        };
        for next in [Some("another".to_owned()), None] {
            let (send, pending) = tokio::sync::oneshot::channel();
            cx.update(|window, cx| {
                content.update(cx, |content, cx| {
                    content.open_prepared(
                        "first".into(),
                        origin(1),
                        async move { pending.await.map_err(|_| "closed".to_owned()) },
                        window,
                        cx,
                    );
                    content.select(Some("first".into()), cx);
                    if next.is_some() {
                        content.open_prepared(
                            "another".into(),
                            origin(2),
                            std::future::ready(Ok(Document::plans_viewer("another".into()))),
                            window,
                            cx,
                        );
                    }
                    content.select(next, cx);
                })
            });
            assert!(
                send.send(Document::plans_viewer("first loaded".into()))
                    .is_ok()
            );
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(40));
            cx.run_until_parked();
            content.update(cx, |content, cx| {
                content.select(Some("first".into()), cx);
                assert_eq!(content.document("first").unwrap().html(), "first loaded");
                content.close("first");
            });
        }
    }

    #[gpui::test]
    fn prepared_viewer_keeps_its_read_during_outage_and_clears_on_recovery(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let health = cx.update(|cx| {
            let health = lifecycle::HealthFixture::install(&runtime, cx);
            health.ready("fixture".into(), 0, cx);
            health
        });
        let (view, cx) =
            cx.add_window_view(|window, cx| TestView(cx.new(|cx| ContentWindow::new(window, cx))));
        let content = view.read_with(cx, |view, _| view.0.clone());
        let origin = Origin {
            workspace: 1,
            pane: 1,
            source: "plans".into(),
        };
        cx.update(|window, cx| {
            content.update(cx, |content, cx| {
                content.open_prepared(
                    "plans".into(),
                    origin.clone(),
                    std::future::ready(Ok(Document::plans_viewer("last plan".into()))),
                    window,
                    cx,
                );
                content.select(Some("plans".into()), cx);
            });
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        assert_eq!(
            content.read_with(cx, |content, _| content
                .document("plans")
                .unwrap()
                .html()
                .to_owned()),
            "last plan"
        );
        let (send, pending) = tokio::sync::oneshot::channel();
        cx.update(|window, cx| {
            content.update(cx, |content, cx| {
                content.open_prepared(
                    "plans".into(),
                    origin,
                    async move { pending.await.map_err(|_| "closed".to_owned()) },
                    window,
                    cx,
                );
            });
            health.stopped(cx);
        });
        cx.run_until_parked();
        content.read_with(cx, |content, _| {
            assert!(content.failure("plans").is_some());
            assert_eq!(content.document("plans").unwrap().html(), "last plan");
        });
        assert!(send.send(Document::plans_viewer("new plan".into())).is_ok());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        content.read_with(cx, |content, _| {
            assert!(content.failure("plans").is_some());
            assert_eq!(content.document("plans").unwrap().html(), "new plan");
        });
        cx.update(|_, cx| health.ready("fixture".into(), 0, cx));
        cx.run_until_parked();
        content.read_with(cx, |content, _| {
            assert!(content.failure("plans").is_none());
            assert_eq!(content.document("plans").unwrap().html(), "new plan");
        });
    }

    #[gpui::test]
    fn window_covers_reject_closed_surface_and_snapshot_completions(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.html"), "<h1>First</h1>").unwrap();
        let (entity, cx) = cx.add_window_view(|window, cx| {
            let entity = cx.new(|cx| ContentWindow::new(window, cx));
            TestView(entity)
        });
        let content = cx.read(|cx| entity.read(cx).0.clone());
        cx.update(|window, cx| {
            content.update(cx, |this, cx| {
                this.open(
                    "a".into(),
                    ContentRequest {
                        remote: None,
                        local: None,
                        root: root.path().into(),
                        relative: "a.html".into(),
                        workspace: 1,
                        pane: 7,
                        dark: true,
                    },
                    window,
                    cx,
                );
                this.select(Some("a".into()), cx);
                let entry = this.entries.get_mut("a").unwrap();
                let ticket = entry.viewer.begin_content(Origin {
                    workspace: 1,
                    pane: 0,
                    source: root.path().join("a.html"),
                });
                entry.viewer.complete_content(
                    &ticket,
                    Document::local_file(root.path(), Path::new("a.html"), true),
                );
                entry.viewer.complete_navigation(&ticket, Ok(()));
                let geometry = Geometry {
                    x: 0.,
                    y: 0.,
                    width: 100.,
                    height: 80.,
                    scale: 2.,
                };
                entry.viewer.select(true, Some(geometry));
                let scope = cx.focus_handle();
                let fallback = cx.focus_handle();
                let unmounted = cx.focus_handle();
                unmounted.focus(window, cx);
                this.set_focus_target(scope, fallback.clone());
                this.picker = true;
                this.sync_covers(window, cx);
                let old = this.entries["a"].viewer.pending_ticket_for_test();
                assert_eq!(this.entries["a"].viewer.state(), State::SnapshotPending);
                // A deferred popup nested over the picker must outlive picker cancellation.
                let popup = gpui::base::GlobalState::register_deferred_popover(cx);
                this.sync_covers(window, cx);
                this.picker = false;
                this.sync_covers(window, cx);
                assert_ne!(this.entries["a"].viewer.state(), State::Visible);
                drop(popup);
                this.sync_covers(window, cx);
                assert!(fallback.is_focused(window));
                let entry = this.entries.get_mut("a").unwrap();
                assert!(
                    !entry
                        .viewer
                        .complete_snapshot(&old, Err("late".into()), Instant::now())
                );
                assert_eq!(entry.viewer.state(), State::Hidden); // fresh prepaint required
                entry.viewer.select(true, Some(geometry));
                assert_eq!(entry.viewer.state(), State::Visible);
                this.close("a");
                assert!(!this.entries.contains_key("a"));
                this.open(
                    "a".into(),
                    ContentRequest {
                        remote: None,
                        local: None,
                        root: root.path().into(),
                        relative: "a.html".into(),
                        workspace: 1,
                        pane: 7,
                        dark: true,
                    },
                    window,
                    cx,
                );
                assert!(
                    !this
                        .entries
                        .get_mut("a")
                        .unwrap()
                        .viewer
                        .complete_content(&ticket, Err("old load".into()))
                );
            })
        });
        let popup = cx.update(|_, cx| gpui::base::GlobalState::register_deferred_popover(cx));
        cx.run_until_parked();
        cx.read(|cx| assert!(content.read(cx).covered[1]));
        drop(popup);
    }
    struct TestView(Entity<ContentWindow>);
    impl Render for TestView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }
}
