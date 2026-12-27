//! Iced's managed Chrome controls and memory-only evidence, using the task
//! host's browser service. The embedded Page view has a separate identity/store.
use crate::{
    Shell,
    task_host::GpuiTaskHost,
    theme::Palette,
    workspace_bar::{Browser, BrowserAction, Colors},
};
use gitterm_browser::browser_control::{
    BrowserCaptureMode, BrowserEvidence, BrowserState, BrowserStatus, BrowserTelemetrySnapshot,
};
use gitterm_browser::browser_mcp::{BrowserSnapshotMode, BrowserUiRequest, BrowserUiResponse};
use gpui::{
    App, Context, FocusHandle, Image, ImageFormat, Task, Window, div, img, prelude::*, px, rgb,
    rgba,
};
use gpui_component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime},
};

#[derive(Clone)]
pub(crate) enum Host {
    Agent {
        link: Arc<dyn crate::local_agent::LocalAgentLink>,
        runtime: tokio::runtime::Handle,
        push: bool,
        generation: u64,
        link_generation: String,
    },
}
impl Host {
    fn generation(&self) -> u64 {
        match self {
            Self::Agent { generation, .. } => *generation,
        }
    }
    fn runtime(&self) -> tokio::runtime::Handle {
        match self {
            Self::Agent { runtime, .. } => runtime.clone(),
        }
    }
    async fn remote(
        &self,
        request: gitterm_browser::browser_mcp::BrowserUiRequest,
    ) -> Result<gitterm_browser::browser_mcp::BrowserUiResponse, String> {
        let link = match self {
            Self::Agent { link, .. } => link.clone(),
        };
        tokio::task::spawn_blocking(move || link.browser_ui(request))
            .await
            .map_err(|e| format!("Browser UI worker: {e}"))?
    }
    async fn action(&self, action: BrowserAction) -> Result<Option<BrowserStatus>, String> {
        use gitterm_browser::browser_mcp::BrowserUiRequest as R;
        let request = match action {
            BrowserAction::Open => R::Open,
            BrowserAction::Focus => R::Focus,
            BrowserAction::Disconnect => R::Disconnect,
            BrowserAction::Evidence => return Ok(None),
        };
        self.remote(request).await.map(|r| r.status)
    }
    fn pushes_updates(&self) -> bool {
        match self {
            Self::Agent { push, .. } => *push,
        }
    }

    async fn snapshot(
        &self,
        mode: BrowserSnapshotMode,
        publication: Publication,
    ) -> Result<BrowserUiResponse, String> {
        let Self::Agent {
            link_generation, ..
        } = self;
        self.remote(BrowserUiRequest::Snapshot {
            labels: publication.labels,
            link_generation: link_generation.clone(),
            callers: publication.callers,
            mode,
        })
        .await
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Publication {
    labels: HashMap<String, String>,
    callers: Vec<String>,
}

pub(crate) struct State {
    available: bool,
    status: Option<BrowserStatus>,
    action: Option<BrowserAction>,
    error: Option<String>,
    publication_error: Option<String>,
    sticky: bool,
    telemetry: BrowserTelemetrySnapshot,
    source_generation: u64,
    desired: Publication,
    sent: Option<Publication>,
    publishing: bool,
    revision: Option<u64>,
    visible: bool,
    dirty: bool,
    fetching: bool,
    hint_timer: Option<(SystemTime, Task<()>)>,
    evidence_timer: Option<Task<()>>,
    images: HashMap<u64, Arc<Image>>,
    pub evidence_open: bool,
    focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    /// Compare time-dependent projections against what actually drew.
    drawn: std::cell::RefCell<Option<Browser>>,
}
impl State {
    #[cfg(test)]
    pub(crate) fn server_stopped(&mut self, error: String) {
        self.available = false;
        self.status = None;
        self.action = None;
        self.error = Some(error);
        self.sticky = false;
        self.telemetry.active_agent_operation = None;
    }
    pub fn new(cx: &App) -> Self {
        Self {
            available: false,
            status: None,
            action: None,
            error: None,
            publication_error: None,
            sticky: false,
            telemetry: Default::default(),
            source_generation: 0,
            desired: Default::default(),
            sent: None,
            publishing: false,
            revision: None,
            visible: false,
            dirty: true,
            fetching: false,
            hint_timer: None,
            evidence_timer: None,
            images: Default::default(),
            evidence_open: false,
            focus: cx.focus_handle(),
            return_focus: None,
            drawn: Default::default(),
        }
    }
    fn source(&mut self, generation: u64) {
        if self.source_generation != generation {
            self.source_generation = generation;
            self.telemetry = Default::default();
            self.images.clear();
            self.sent = None;
            self.revision = None;
            self.dirty = true;
            self.fetching = false;
            self.publishing = false;
            self.status = None;
            self.action = None;
            self.error = None;
            self.publication_error = None;
            self.sticky = false;
        }
    }
    pub fn drew(&self, bar: &Browser) {
        if self.drawn.borrow().as_ref() != Some(bar) {
            *self.drawn.borrow_mut() = Some(bar.clone());
        }
    }
    fn bar_changed(&self, colors: Colors) -> bool {
        self.drawn.borrow().as_ref() != Some(&self.bar(colors))
    }

    fn hint_deadline(&self) -> Option<SystemTime> {
        if !self.available
            || self.action.is_some()
            || self.visible_error().is_some()
            || self.telemetry.active_agent_operation.is_some()
        {
            return None;
        }
        let outcome = self.telemetry.last_agent_operation.as_ref()?;
        outcome
            .finished_at
            .checked_add(Duration::from_secs(if outcome.error.is_some() {
                8
            } else {
                2
            }))
    }

    fn running(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|s| s.state == BrowserState::Running)
    }
    fn visible_error(&self) -> Option<&String> {
        self.error.as_ref().or(self.publication_error.as_ref())
    }

    pub fn bar(&self, c: Colors) -> Browser {
        let error = self.visible_error();
        let (mut hint, mut color) = if !self.available && error.is_none() {
            ("Browser unavailable".to_string(), c.red)
        } else if let Some(action) = self.action {
            (
                match action {
                    BrowserAction::Open => "Opening browser…",
                    BrowserAction::Focus => "Focusing browser…",
                    _ => "Disconnecting…",
                }
                .into(),
                c.yellow,
            )
        } else if let Some(error) = error {
            let first = error.lines().next().unwrap_or(error).trim();
            let short: String = first.chars().take(40).collect();
            (
                format!(
                    "Browser · {short}{}",
                    if first.chars().count() > 40 {
                        "…"
                    } else {
                        ""
                    }
                ),
                c.red,
            )
        } else if self.running() {
            ("Browser live".into(), c.green)
        } else {
            ("Browser idle".into(), c.muted)
        };
        let mut driving = false;
        if self.available && self.action.is_none() && error.is_none() {
            if let Some(activity) = &self.telemetry.active_agent_operation {
                hint = format!("Agent · {}", activity.operation.active_label());
                color = Palette::for_mode(c.dark).lavender;
                driving = true;
            } else if let Some(outcome) = &self.telemetry.last_agent_operation {
                let age = outcome.finished_at.elapsed().unwrap_or_default();
                if outcome.error.is_some() && age < Duration::from_secs(8) {
                    hint = format!("Agent · {} failed", outcome.operation.active_label());
                    color = c.red;
                } else if outcome.error.is_none() && age < Duration::from_secs(2) {
                    hint = format!("Agent · {}", outcome.operation.completed_label());
                    color = c.green;
                }
            }
        }
        Browser {
            hint,
            error: error.cloned(),
            color,
            driving,
            action: (self.available && self.action.is_none()).then_some(
                if self.running() && error.is_none() {
                    BrowserAction::Focus
                } else {
                    BrowserAction::Open
                },
            ),
            has_evidence: !self.images.is_empty(),
        }
    }
    fn telemetry(&mut self, telemetry: BrowserTelemetrySnapshot) {
        // A response may lag a previously applied operation.
        if telemetry.revision < self.telemetry.revision {
            return;
        }
        self.images
            .retain(|id, _| telemetry.evidence.iter().any(|e| e.id == *id));
        for capture in &telemetry.evidence {
            self.images.entry(capture.id).or_insert_with(|| {
                Arc::new(Image::from_bytes(
                    ImageFormat::Png,
                    capture.screenshot_png.as_ref().clone(),
                ))
            });
        }
        self.telemetry = telemetry;
    }
}

fn evidence_changed(before: &BrowserTelemetrySnapshot, after: &BrowserTelemetrySnapshot) -> bool {
    fn error(telemetry: &BrowserTelemetrySnapshot) -> Option<(&str, &str)> {
        let outcome = telemetry.last_agent_operation.as_ref()?;
        Some((outcome.operation.active_label(), outcome.error.as_deref()?))
    }
    error(before) != error(after)
        || !before
            .evidence
            .iter()
            .map(|capture| capture.id)
            .eq(after.evidence.iter().map(|capture| capture.id))
}

/// Iced `paired_browser_evidence`: latest plus best matching target of the
/// same caller. Never compare images belonging to different callers.
fn paired(evidence: &[BrowserEvidence]) -> Vec<&BrowserEvidence> {
    let Some(anchor) = evidence.iter().max_by_key(|e| e.id) else {
        return vec![];
    };
    let candidates = || {
        evidence
            .iter()
            .filter(|e| e.owner == anchor.owner && e.target != anchor.target)
    };
    let partner = candidates()
        .filter(|e| {
            e.label == anchor.label
                && e.capture_mode == anchor.capture_mode
                && e.viewport == anchor.viewport
        })
        .max_by_key(|e| e.id)
        .or_else(|| {
            candidates()
                .filter(|e| e.label == anchor.label)
                .max_by_key(|e| e.id)
        })
        .or_else(|| candidates().max_by_key(|e| e.id));
    evidence
        .iter()
        .filter(|e| e.id == anchor.id || partner.is_some_and(|p| p.id == e.id))
        .take(2)
        .collect()
}

#[cfg(test)]
pub(crate) struct FixtureHost(Host);

#[cfg(test)]
impl gpui::Global for FixtureHost {}

#[cfg(test)]
thread_local! {
    static LABEL_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TIMER_REGISTRATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TIMER_WAKES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EVIDENCE_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn host(cx: &App) -> Option<Host> {
    #[cfg(test)]
    if let Some(host) = cx.try_global::<FixtureHost>() {
        return Some(host.0.clone());
    }
    cx.try_global::<GpuiTaskHost>()?.0.read(cx).browser_host()
}

pub(crate) fn bottom_label(root: &std::path::Path) -> String {
    let repo = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.display().to_string());
    format!("{repo} terminal")
}

impl Shell {
    pub(crate) fn browser_labels(&self, cx: &App) -> HashMap<String, String> {
        #[cfg(test)]
        LABEL_WALKS.set(LABEL_WALKS.get() + 1);
        self.workspaces
            .iter()
            .flat_map(|w| {
                let bottom = crate::bottom_pane_ids(w, cx);
                w.panes.iter().map(move |(id, p)| (bottom.contains(id), p))
            })
            .filter_map(|(bottom, p)| {
                let p = p.read(cx);
                let target = match &p.content {
                    crate::pane::PaneContent::PreviewChat(chat) => Some(chat.read(cx).target()),
                    _ => p.session.clone(),
                }?;
                Some((
                    if bottom {
                        format!("terminal-{}", target.tab_id)
                    } else {
                        target.session_uid
                    },
                    if bottom {
                        p.browser_owner_label.clone().unwrap_or_else(|| {
                            bottom_label(
                                p.imported_tab
                                    .as_ref()
                                    .map(|tab| std::path::Path::new(&tab.dir))
                                    .or(p.terminal_cwd.as_deref())
                                    .unwrap_or_else(|| std::path::Path::new("")),
                            )
                        })
                    } else {
                        p.terminal_title.clone().unwrap_or_else(|| p.title.clone())
                    },
                ))
            })
            .collect()
    }
    pub(crate) fn observe_browser_visibility(&mut self, window: &Window, cx: &mut Context<Self>) {
        let shell = cx.weak_entity();
        self._subscriptions
            .push(window.observe_window_visibility(move |visibility, _, cx| {
                let _ = shell.update(cx, |shell, cx| {
                    shell.browser_visibility(visibility.is_visible(), cx)
                });
            }));
        self.browser_visibility(window.is_visible(), cx);
        self.browser_link_changed(cx);
    }

    fn browser_visibility(&mut self, visible: bool, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.browser.visible, visible) == visible {
            return;
        }
        if !visible {
            self.browser.hint_timer = None;
            self.browser.evidence_timer = None;
            return;
        }
        // STAGE9-FLOOR: Older agents cannot report changes between shows.
        let host = host(cx);
        if host.as_ref().is_some_and(|host| !host.pushes_updates()) {
            self.browser.dirty = true;
        }
        if !self.browser.dirty {
            self.redraw_browser(cx);
        }
        if self.browser.publication_error.is_some()
            && let Some(host) = host
        {
            self.publish_browser_callers(host, cx);
        }
        self.refresh_browser(cx);
    }

    pub(crate) fn browser_link_changed(&mut self, cx: &mut Context<Self>) {
        let host = host(cx);
        self.browser
            .source(host.as_ref().map_or(0, Host::generation));
        self.browser.available = host.is_some();
        if crate::safe_mode::active(cx) {
            self.redraw_browser(cx);
            return;
        }
        if host.as_ref().is_some_and(|host| !host.pushes_updates()) {
            self.sync_browser_callers(cx);
            self.refresh_browser(cx);
        }
        self.redraw_browser(cx);
    }

    pub(crate) fn browser_revision(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.browser.revision.is_some_and(|old| old >= revision) {
            return;
        }
        let ready = self.browser.revision.replace(revision).is_none();
        self.browser.dirty = true;
        if ready {
            self.sync_browser_callers(cx);
        } else if self.browser.publication_error.is_some()
            && let Some(host) = host(cx)
        {
            self.publish_browser_callers(host, cx);
        }
        self.refresh_browser(cx);
    }

    pub(crate) fn sync_browser_callers(&mut self, cx: &mut Context<Self>) {
        let Some(host) = host(cx).filter(|_| !crate::safe_mode::active(cx)) else {
            return;
        };
        if host.pushes_updates() && self.browser.revision.is_none() {
            return;
        }
        #[cfg(test)]
        let fixture;
        let callers = match cx.try_global::<GpuiTaskHost>() {
            Some(owner) => &owner.0.read(cx).terminal_callers,
            #[cfg(test)]
            None if cx.try_global::<FixtureHost>().is_some() => {
                fixture = self.terminal_callers(cx);
                &fixture
            }
            None => return,
        };
        let owner = self.owner.read(cx);
        let local_workspaces: std::collections::HashSet<_> = self
            .workspaces
            .iter()
            .filter(|state| {
                owner.iced_workspace(state.workspace.id).is_some_and(|saved| {
                    !saved.is_legacy_remote()
                        && !matches!(
                            saved.location,
                            Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
                        )
                })
            })
            .map(|state| state.runtime_uid)
            .collect();
        let mut callers: Vec<_> = callers
            .iter()
            .filter(|caller| local_workspaces.contains(&caller.workspace_uid))
            .map(|caller| caller.target.session_uid.clone())
            .collect();
        callers.sort();
        callers.dedup();
        self.browser.desired = Publication {
            callers,
            labels: self.browser_labels(cx),
        };
        self.publish_browser_callers(host, cx);
    }

    fn publish_browser_callers(&mut self, host: Host, cx: &mut Context<Self>) {
        let push = host.pushes_updates();
        if crate::safe_mode::active(cx)
            || self.browser.publishing
            || (!push && self.browser.fetching)
            || self.browser.sent.as_ref() == Some(&self.browser.desired)
        {
            return;
        }
        self.browser.publishing = true;
        let publication = self.browser.desired.clone();
        let attempted = publication.clone();
        let generation = host.generation();
        let mode = if push {
            BrowserSnapshotMode::Publish
        } else {
            // STAGE9-FLOOR: The legacy agent applies caller changes with its full snapshot.
            BrowserSnapshotMode::Full
        };
        let display =
            !push && self.browser.visible && self.browser.dirty && self.browser.action.is_none();
        if display {
            self.browser.dirty = false;
        }
        let job = host
            .runtime()
            .spawn(async move { host.snapshot(mode, publication).await });
        cx.spawn(async move |shell, cx| {
            let result = job.await.unwrap_or_else(|error| Err(error.to_string()));
            let _ = shell.update(cx, |shell, cx| {
                let Some(host) = self::host(cx).filter(|host| host.generation() == generation)
                else {
                    return;
                };
                shell.browser.publishing = false;
                let desired_changed = shell.browser.desired != attempted;
                shell.browser.sent = result.is_ok().then_some(attempted);
                shell.browser.publication_error = result.as_ref().err().cloned();
                if let Some(error) = &shell.browser.publication_error {
                    eprintln!("Sync browser callers: {error}");
                }
                if display && !shell.browser.visible {
                    shell.browser.dirty = true;
                }
                if shell.browser.visible {
                    if display && shell.browser.action.is_none() {
                        shell.accept_browser_snapshot(result, cx);
                    } else {
                        shell.redraw_browser(cx);
                    }
                }
                if desired_changed {
                    shell.publish_browser_callers(host, cx);
                }
                shell.refresh_browser(cx);
            });
        })
        .detach();
    }

    fn refresh_browser(&mut self, cx: &mut Context<Self>) {
        if !self.browser.visible
            || !self.browser.dirty
            || self.browser.fetching
            || self.browser.action.is_some()
            || crate::safe_mode::active(cx)
        {
            return;
        }
        let Some(host) = host(cx) else { return };
        let (mode, publication) = if host.pushes_updates() {
            if self.browser.revision.is_none() {
                return;
            }
            (BrowserSnapshotMode::Display, Publication::default())
        } else {
            // STAGE9-FLOOR: A legacy display fetch must carry the current callers.
            if self.browser.publishing {
                return;
            }
            (BrowserSnapshotMode::Full, self.browser.desired.clone())
        };
        self.browser.dirty = false;
        self.browser.fetching = true;
        let generation = host.generation();
        let legacy_publication = (mode == BrowserSnapshotMode::Full).then(|| publication.clone());
        let job = host
            .runtime()
            .spawn(async move { host.snapshot(mode, publication).await });
        cx.spawn(async move |shell, cx| {
            let result = job.await.unwrap_or_else(|error| Err(error.to_string()));
            let _ = shell.update(cx, |shell, cx| {
                let Some(host) = self::host(cx).filter(|host| host.generation() == generation)
                else {
                    return;
                };
                shell.browser.fetching = false;
                let desired_changed = legacy_publication
                    .as_ref()
                    .is_some_and(|publication| *publication != shell.browser.desired);
                if let Some(publication) = legacy_publication {
                    shell.browser.sent = result.is_ok().then_some(publication);
                    shell.browser.publication_error = result.as_ref().err().cloned();
                }
                if !shell.browser.visible {
                    shell.browser.dirty = true;
                } else if shell.browser.action.is_none() {
                    shell.accept_browser_snapshot(result, cx);
                }
                if desired_changed {
                    shell.publish_browser_callers(host, cx);
                }
                shell.refresh_browser(cx);
            });
        })
        .detach();
    }

    fn accept_browser_snapshot(
        &mut self,
        result: Result<BrowserUiResponse, String>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(response) => {
                if let Some(status) = response.status {
                    self.browser.status = Some(status);
                    if !self.browser.sticky {
                        self.browser.error = None;
                    }
                } else {
                    self.browser.error = Some("Agent browser status missing".into());
                }
                let evidence_changed = self.browser.evidence_open
                    && response.telemetry.revision >= self.browser.telemetry.revision
                    && evidence_changed(&self.browser.telemetry, &response.telemetry);
                self.browser.telemetry(response.telemetry);
                if evidence_changed {
                    self.chrome.redraw_browser_evidence(cx);
                }
            }
            Err(error) => {
                self.browser.error = Some(format!("managed browser refresh failed: {error}"));
                self.browser.sticky = false;
            }
        }
        self.redraw_browser(cx);
    }

    fn redraw_browser(&mut self, cx: &mut Context<Self>) {
        if !self.browser.visible || !crate::chat::policy::is_live(cx) {
            return;
        }
        let colors = Colors::new(gpui_component::Theme::global(cx).mode.is_dark());
        if self.browser.bar_changed(colors) {
            self.chrome.redraw_browser_bar(cx);
        }
        let deadline = self.browser.hint_deadline().and_then(|deadline| {
            let delay = deadline.duration_since(SystemTime::now()).ok()?;
            (!delay.is_zero()).then_some((deadline, delay))
        });
        if self.browser.hint_timer.as_ref().map(|(time, _)| *time) != deadline.map(|(time, _)| time)
        {
            let executor = cx.background_executor().clone();
            self.browser.hint_timer = deadline.map(|(when, delay)| {
                #[cfg(test)]
                TIMER_REGISTRATIONS.set(TIMER_REGISTRATIONS.get() + 1);
                let timer = executor.timer(delay);
                let task = cx.spawn(async move |shell, cx| {
                    timer.await;
                    #[cfg(test)]
                    TIMER_WAKES.set(TIMER_WAKES.get() + 1);
                    let _ = shell.update(cx, |shell, cx| {
                        shell.browser.hint_timer = None;
                        shell.redraw_browser(cx);
                    });
                });
                (when, task)
            });
        }
        self.count_browser_evidence(cx);
    }

    fn count_browser_evidence(&mut self, cx: &mut Context<Self>) {
        if !self.browser.visible || !self.browser.evidence_open {
            self.browser.evidence_timer = None;
            return;
        }
        if self.browser.evidence_timer.is_some() || self.browser.telemetry.evidence.is_empty() {
            return;
        }
        #[cfg(test)]
        TIMER_REGISTRATIONS.set(TIMER_REGISTRATIONS.get() + 1);
        let timer = cx.background_executor().timer(Duration::from_secs(1));
        self.browser.evidence_timer = Some(cx.spawn(async move |shell, cx| {
            timer.await;
            #[cfg(test)]
            TIMER_WAKES.set(TIMER_WAKES.get() + 1);
            let _ = shell.update(cx, |shell, cx| {
                shell.browser.evidence_timer = None;
                if shell.browser.visible && shell.browser.evidence_open {
                    shell.chrome.redraw_browser_evidence(cx);
                    shell.count_browser_evidence(cx);
                }
            });
        }));
    }

    pub(crate) fn browser_evidence_element(&self) -> Option<impl IntoElement + use<>> {
        self.browser
            .evidence_open
            .then(|| self.chrome.browser_evidence())
    }

    pub(crate) fn browser_action(
        &mut self,
        action: BrowserAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == BrowserAction::Evidence {
            if !self.browser.images.is_empty() {
                self.browser.return_focus = window.focused(cx);
                self.browser.evidence_open = true;
                self.browser.focus.focus(window, cx);
                self.browser.dirty = true;
                self.refresh_browser(cx);
                self.count_browser_evidence(cx);
                cx.notify();
            }
            return;
        }
        if self.browser.action.is_some() {
            return;
        }
        let Some(host) = host(cx) else {
            if !crate::chat::policy::is_live(cx) {
                let label = if action == BrowserAction::Focus {
                    "Focus browser"
                } else {
                    "Open browser"
                };
                self.chrome_unavailable(label, cx);
                return;
            }
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Managed browser controls are unavailable".into());
                cx.notify();
            });
            return;
        };
        self.browser.action = Some(action);
        self.browser.error = None;
        self.browser.sticky = false;
        let runtime = host.runtime();
        let generation = host.generation();
        let job = runtime.spawn(async move { host.action(action).await });
        cx.spawn(async move |shell: gpui::WeakEntity<Self>, cx| {
            let result = job
                .await
                .unwrap_or_else(|e| Err(format!("managed browser action failed: {e}")));
            let _ = shell.update(cx, |shell, cx| {
                if self::host(cx).is_none_or(|host| host.generation() != generation) {
                    return;
                }
                shell.browser.action = None;
                match result {
                    Ok(status) => {
                        if let Some(status) = status {
                            shell.browser.status = Some(status);
                        }
                        shell.browser.error = None;
                        shell.browser.sticky = false;
                    }
                    Err(error) => {
                        eprintln!("{error}");
                        shell.browser.error = Some(error);
                        shell.browser.sticky = true;
                    }
                }
                shell.browser.dirty = true;
                shell.redraw_browser(cx);
                shell.refresh_browser(cx);
            });
        })
        .detach();
        self.redraw_browser(cx);
    }
    pub(crate) fn close_browser_evidence(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.browser.evidence_open {
            return false;
        }
        self.browser.evidence_open = false;
        self.browser.evidence_timer = None;
        self.browser
            .return_focus
            .take()
            .unwrap_or_else(|| self.focus.clone())
            .focus(window, cx);
        cx.notify();
        true
    }
    pub(crate) fn browser_evidence_view(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.browser.evidence_open {
            return None;
        }
        #[cfg(test)]
        EVIDENCE_RENDERS.set(EVIDENCE_RENDERS.get() + 1);
        let captures = paired(&self.browser.telemetry.evidence);
        let p = Palette::current(cx);
        let text =
            |label: String, color| div().text_size(px(11.)).text_color(rgb(color)).child(label);
        let mut row = div().flex().gap(px(12.)).flex_1().min_h_0();
        for capture in &captures {
            let mode = match capture.capture_mode {
                BrowserCaptureMode::Viewport => "viewport",
                BrowserCaptureMode::FullPage => "full page",
            };
            row = row.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(6.))
                    .p(px(10.))
                    .bg(rgb(p.base))
                    .child(text(
                        format!("{} · {}", capture.target, capture.label),
                        p.blue,
                    ))
                    .child(text(
                        if capture.title.trim().is_empty() {
                            "Untitled page".into()
                        } else {
                            capture.title.clone()
                        },
                        p.text,
                    ))
                    .child(text(
                        capture
                            .display_url
                            .clone()
                            .unwrap_or_else(|| "URL unavailable".into()),
                        p.subtext0,
                    ))
                    .child(text(
                        format!(
                            "{} × {} · {mode} · {} console · {} network",
                            capture.viewport.width,
                            capture.viewport.height,
                            capture.console_error_count,
                            capture.failed_request_count
                        ),
                        if capture.console_error_count + capture.failed_request_count > 0 {
                            p.red
                        } else {
                            p.subtext0
                        },
                    ))
                    .children(self.browser.images.get(&capture.id).map(|image| {
                        img(image.clone())
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .object_fit(gpui::ObjectFit::Contain)
                    })),
            );
        }
        let size = window.viewport_size();
        let mut card = div()
            .id("browser-evidence-card")
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(16.))
            .w((size.width - px(80.)).max(px(320.)).min(px(1320.)))
            .h((size.height - px(100.)).max(px(300.)).min(px(780.)))
            .bg(rgb(p.mantle))
            .border_1()
            .border_color(rgb(p.border))
            .rounded(px(8.))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(text("Browser evidence comparison".into(), p.text))
                    .child(
                        Button::new("browser-evidence-close")
                            .debug_selector(|| "browser-evidence-close".into())
                            .ghost()
                            .small()
                            .label("Close")
                            .on_click(cx.listener(|shell, _, window, cx| {
                                shell.close_browser_evidence(window, cx);
                            })),
                    ),
            )
            .child(text(
                format!(
                    "{} capture{} · memory only",
                    captures.len(),
                    if captures.len() == 1 { "" } else { "s" }
                ),
                p.subtext0,
            ))
            .child(text(
                "Best-matching labels, capture modes, and viewports are paired automatically"
                    .into(),
                p.blue,
            ));
        if let Some(capture) = captures.last() {
            card = card.child(text(
                format!(
                    "{} · {} × {} · {} · {}s ago",
                    capture.label,
                    capture.viewport.width,
                    capture.viewport.height,
                    if capture.viewport.mobile {
                        "mobile"
                    } else {
                        "desktop"
                    },
                    capture.captured_at.elapsed().unwrap_or_default().as_secs()
                ),
                p.subtext0,
            ));
        }
        if let Some(outcome) = &self.browser.telemetry.last_agent_operation
            && let Some(error) = &outcome.error
        {
            card = card.child(text(
                format!("{} failed: {error}", outcome.operation.active_label()),
                p.red,
            ));
        }
        Some(
            div()
                .id("browser-evidence")
                .debug_selector(|| "browser-evidence".into())
                .absolute()
                .inset_0()
                .occlude()
                .track_focus(&self.browser.focus)
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x11111bdd))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|shell, _, window, cx| {
                        shell.close_browser_evidence(window, cx);
                    }),
                )
                .on_key_down(
                    cx.listener(|shell, event: &gpui::KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" {
                            shell.close_browser_evidence(window, cx);
                        }
                        cx.stop_propagation();
                    }),
                )
                .child(card.child(row))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_browser::browser_control::BrowserViewport;
    use std::time::SystemTime;
    #[derive(Default)]
    struct BrowserFixture {
        requests: std::sync::Mutex<Vec<(BrowserSnapshotMode, Publication)>>,
        applied: std::sync::Mutex<Publication>,
        status: std::sync::Mutex<Option<BrowserStatus>>,
        telemetry: std::sync::Mutex<BrowserTelemetrySnapshot>,
        fail_next_snapshot: std::sync::atomic::AtomicBool,
    }

    impl crate::local_agent::LocalAgentLink for BrowserFixture {
        fn connect(
            &self,
            _: crate::local_agent::Hello,
        ) -> Result<crate::local_agent::Connection, String> {
            Err("browser display fixture uses an isolated link".into())
        }

        fn browser_ui(&self, request: BrowserUiRequest) -> Result<BrowserUiResponse, String> {
            let BrowserUiRequest::Snapshot {
                mode,
                labels,
                callers,
                ..
            } = request
            else {
                panic!("unexpected action");
            };
            let publication = Publication { labels, callers };
            self.requests
                .lock()
                .unwrap()
                .push((mode, publication.clone()));
            if mode != BrowserSnapshotMode::Display {
                if self
                    .fail_next_snapshot
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err("fixture refused caller publication".into());
                }
                *self.applied.lock().unwrap() = publication;
            }
            Ok(BrowserUiResponse {
                status: self.status.lock().unwrap().clone(),
                telemetry: self.telemetry.lock().unwrap().clone(),
            })
        }
    }

    #[gpui::test]
    fn browser_push_budget_at_seventy_panes(cx: &mut gpui::TestAppContext) {
        use crate::idle_redraw_tests::{
            self, PANE_RENDERS, SHELL_RENDERS, SPINE_CLOCK_TICKS, TASK_PANE_SYNCS,
        };
        use crate::typing_redraw_tests::BARS;
        use gitterm_browser::browser_control::{BrowserOperation, BrowserOperationActivity};

        let _cleanup = crate::test_app::Cleanup::new(cx);
        let host_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let fixture = Arc::new(BrowserFixture::default());
        let status = |state| BrowserStatus {
            state,
            profile_dir: std::path::PathBuf::from("fixture-profile"),
            devtools_port: None,
            process_id: None,
            target_id: None,
            active_target: None,
            detail: None,
        };
        *fixture.status.lock().unwrap() = Some(status(BrowserState::Stopped));
        let as_host = |generation| Host::Agent {
            generation,
            link: fixture.clone(),
            runtime: host_runtime.handle().clone(),
            push: true,
            link_generation: format!("link-{generation}"),
        };
        cx.update(|cx| cx.set_global(FixtureHost(as_host(1))));
        let (root, _checkouts, shell, panes, cx) =
            idle_redraw_tests::big_fixture_sized(cx, false, 40);
        cx.update(|_, cx| {
            crate::chat::policy::install_live(
                gitterm_core::preview::service::ServiceContext::production(
                    &root.path().join("iced"),
                    "browser-budget",
                )
                .unwrap()
                .for_gpui_live(),
                cx,
            )
            .unwrap();
        });
        let idle = |cx: &mut gpui::VisualTestContext| {
            let start = std::time::Instant::now();
            loop {
                cx.run_until_parked();
                if shell.read_with(cx, |shell, _| {
                    !shell.browser.fetching && !shell.browser.publishing
                }) {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "browser RPC did not complete"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let shell_notifications = std::rc::Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            let shell_notifications = shell_notifications.clone();
            cx.observe(&shell, move |_, _| {
                shell_notifications.set(shell_notifications.get() + 1)
            })
        });
        let sample = |name: &str| {
            let requests = fixture.requests.lock().unwrap();
            let counts = [
                requests.len(),
                TIMER_REGISTRATIONS.get(),
                TIMER_WAKES.get(),
                LABEL_WALKS.get(),
                SHELL_RENDERS.get(),
                BARS.get(),
                EVIDENCE_RENDERS.get(),
                PANE_RENDERS.with_borrow(|panes| panes.values().sum()),
                TASK_PANE_SYNCS.get(),
                SPINE_CLOCK_TICKS.get(),
                shell_notifications.get(),
            ];
            eprintln!(
                "browser-push {name} [rpc,timer,wake,labels,shell,bar,evidence,pane,sync,spine,shell_notify] = {counts:?}"
            );
            counts
        };
        let reset = || {
            fixture.requests.lock().unwrap().clear();
            TIMER_REGISTRATIONS.set(0);
            TIMER_WAKES.set(0);
            LABEL_WALKS.set(0);
            SHELL_RENDERS.set(0);
            BARS.set(0);
            EVIDENCE_RENDERS.set(0);
            PANE_RENDERS.with_borrow_mut(|panes| panes.clear());
            TASK_PANE_SYNCS.set(0);
            SPINE_CLOCK_TICKS.set(0);
            shell_notifications.set(0);
        };
        let changed = |revision, cx: &mut gpui::VisualTestContext| {
            shell.update(cx, |shell, cx| shell.browser_revision(revision, cx));
        };
        changed(1, cx);
        idle(cx);
        crate::h2_tests::draw(cx);
        for (name, revision, state) in [
            ("idle with Chrome stopped", 2, BrowserState::Stopped),
            ("idle with Chrome running", 3, BrowserState::Running),
        ] {
            *fixture.status.lock().unwrap() = Some(status(state));
            changed(revision, cx);
            idle(cx);
            crate::h2_tests::draw(cx);
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            reset();
            for _ in 0..60 {
                cx.executor().advance_clock(Duration::from_secs(1));
                cx.run_until_parked();
            }
            let [
                rpc,
                timer,
                wake,
                labels,
                shell,
                bar,
                evidence,
                pane,
                sync,
                spine,
                notify,
            ] = sample(name);
            assert_eq!(
                [rpc, timer, wake, labels, bar, evidence, sync, notify],
                [0; 8]
            );
            assert_eq!(spine, 12);
            // GPUI enters the root and visible pane for a spine frame even
            // when the browser registers no work.
            assert!(shell <= spine && pane <= spine);
        }
        cx.simulate_visibility_change(gpui::WindowVisibility::Hidden);
        reset();
        for revision in 4..24 {
            fixture.telemetry.lock().unwrap().revision = revision;
            changed(revision, cx);
        }
        fixture.telemetry.lock().unwrap().active_agent_operation = Some(BrowserOperationActivity {
            id: 1,
            operation: BrowserOperation::Click,
            started_at: SystemTime::now(),
        });
        idle(cx);
        assert_eq!(sample("hidden, 20 changes"), [0; 11]);
        let check_bar = |name| {
            let [
                rpc,
                timer,
                wake,
                labels,
                shell,
                bar,
                evidence,
                pane,
                sync,
                spine,
                notify,
            ] = sample(name);
            assert_eq!(
                [rpc, timer, wake, labels, bar, evidence, sync, spine, notify],
                [1, 0, 0, 0, 1, 0, 0, 0, 0]
            );
            // A window paint can enter the root and its selected pane. The
            // browser's only notification targets the bar.
            assert!(shell <= 2 && pane <= 2);
        };
        cx.simulate_visibility_change(gpui::WindowVisibility::Visible);
        idle(cx);
        check_bar("show dirty");

        reset();
        shell.update(cx, |shell, cx| {
            {
                let mut telemetry = fixture.telemetry.lock().unwrap();
                telemetry.revision = 24;
                telemetry.active_agent_operation = Some(BrowserOperationActivity {
                    id: 2,
                    operation: BrowserOperation::Navigate,
                    started_at: SystemTime::now(),
                });
            }
            shell.browser_revision(24, cx);
            {
                let mut telemetry = fixture.telemetry.lock().unwrap();
                telemetry.revision = 25;
                telemetry.active_agent_operation = None;
            }
            shell.browser_revision(25, cx);
        });
        idle(cx);
        let [
            rpc,
            timer,
            wake,
            labels,
            shell_renders,
            bar,
            evidence,
            pane,
            sync,
            spine,
            notify,
        ] = sample("visible operation start and finish");
        assert_eq!([timer, wake, labels, evidence, sync, spine, notify], [0; 7]);
        assert_eq!(rpc, 2, "one in flight and one catch-up request");
        assert!((1..=2).contains(&bar));
        assert!(shell_renders <= bar && pane <= bar);

        reset();
        *fixture.status.lock().unwrap() = Some(status(BrowserState::Stopped));
        changed(26, cx);
        idle(cx);
        check_bar("Chrome exit pushed");

        cx.simulate_visibility_change(gpui::WindowVisibility::Hidden);
        let (pane, _) = panes.last().unwrap();
        let target = crate::sessions::fresh_target();
        shell.update(cx, |shell, cx| {
            let terminal = cx.new(|cx| {
                gitterm_terminal::TerminalView::new_deferred(
                    Default::default(),
                    Default::default(),
                    cx,
                )
            });
            pane.update(cx, |pane, cx| {
                pane.content = crate::pane::PaneContent::Terminal(terminal);
                pane.session = Some(target.clone());
                pane.terminal_cwd = Some(root.path().to_path_buf());
                cx.notify();
            });
            shell.sync_task_panes(cx);
        });
        idle(cx);
        reset();
        pane.update(cx, |pane, cx| {
            pane.terminal_title_changed("hidden terminal title", cx);
            cx.notify();
        });
        idle(cx);
        {
            let requests = fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, BrowserSnapshotMode::Publish);
            assert_eq!(
                requests[0]
                    .1
                    .labels
                    .get(&target.session_uid)
                    .map(String::as_str),
                Some("hidden terminal title")
            );
            assert!(requests[0].1.callers.contains(&target.session_uid));
        }
        sample("title changed while hidden");

        reset();
        pane.update(cx, |pane, cx| {
            pane.mark_exited(cx);
            cx.notify();
        });
        idle(cx);
        {
            let requests = fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, BrowserSnapshotMode::Publish);
            assert!(!requests[0].1.callers.contains(&target.session_uid));
        }
        sample("terminal closed while hidden");

        reset();
        cx.update(|_, cx| cx.set_global(FixtureHost(as_host(2))));
        shell.update(cx, |shell, cx| shell.browser_link_changed(cx));
        changed(0, cx);
        idle(cx);
        {
            let requests = fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, BrowserSnapshotMode::Publish);
        }
        sample("agent link replaced while hidden");

        reset();
        fixture
            .fail_next_snapshot
            .store(true, std::sync::atomic::Ordering::SeqCst);
        shell.update(cx, |shell, cx| {
            pane.update(cx, |pane, cx| {
                pane.exited = false;
                pane.terminal_title_changed("title needing retry", cx);
                cx.notify();
            });
            shell.sync_task_panes(cx);
        });
        idle(cx);
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
        assert!(shell.read_with(cx, |shell, _| shell.browser.publication_error.is_some()));
        assert!(
            !fixture
                .applied
                .lock()
                .unwrap()
                .callers
                .contains(&target.session_uid)
        );
        reset();
        changed(1, cx);
        idle(cx);
        assert!(!shell.read_with(cx, |shell, _| shell.browser.publication_error.is_some()));
        {
            let applied = fixture.applied.lock().unwrap();
            assert!(applied.callers.contains(&target.session_uid));
            assert_eq!(applied.labels[&target.session_uid], "title needing retry");
        }
        let counts = sample("hidden revision retries refused publication");
        assert_eq!(counts[0], 1);
        assert_eq!(counts[1..], [0; 10]);

        reset();
        let mut legacy = as_host(3);
        let Host::Agent { push, .. } = &mut legacy;
        *push = false;
        fixture
            .fail_next_snapshot
            .store(true, std::sync::atomic::Ordering::SeqCst);
        cx.update(|_, cx| cx.set_global(FixtureHost(legacy)));
        shell.update(cx, |shell, cx| shell.browser_link_changed(cx));
        idle(cx);
        assert_eq!(
            fixture.requests.lock().unwrap()[0].0,
            BrowserSnapshotMode::Full
        );
        assert!(shell.read_with(cx, |shell, _| shell.browser.publication_error.is_some()));

        reset();
        cx.simulate_visibility_change(gpui::WindowVisibility::Visible);
        idle(cx);
        assert!(shell.read_with(cx, |shell, _| shell.browser.publication_error.is_none()));
        {
            let requests = fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, BrowserSnapshotMode::Full);
        }
        sample("legacy show after failed Ready publication");
    }

    #[gpui::test]
    fn remote_terminals_keep_task_pane_identity_without_browser_grants(
        cx: &mut gpui::TestAppContext,
    ) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let agent = Arc::new(BrowserFixture::default());
        cx.update(|cx| {
            cx.set_global(FixtureHost(Host::Agent {
                generation: 1,
                link: agent,
                runtime: runtime.handle().clone(),
                push: true,
                link_generation: "fixture".into(),
            }))
        });
        let (_root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
            file["remote_agents"] = serde_json::json!([{
                "id": "fixture-mac", "name": "Fixture Mac", "endpoint": "http://127.0.0.1:1",
                "auth": {"type": "token", "token_ref": "fixture"},
            }]);
            file["workspaces"][0]["location"] = serde_json::json!({
                "kind": "remote_agent", "remote_id": "fixture-mac",
                "workspace_id": "remote-work", "root": "/fixture/folder",
            });
        });
        shell.update(cx, |shell, cx| {
            let state = shell
                .workspaces
                .iter()
                .find(|state| {
                    shell
                        .owner
                        .read(cx)
                        .iced_workspace(state.workspace.id)
                        .and_then(crate::workspace_config::workspace_remote_id)
                        .is_some()
                })
                .expect("the fixture's remote workspace");
            let session = state.sessions.first().unwrap();
            let pane = state.panes[&crate::session_pane_id(session.id)].clone();
            let target = crate::sessions::fresh_target();
            pane.update(cx, |pane, cx| {
                pane.content = crate::pane::PaneContent::Terminal(cx.new(|cx| {
                    gitterm_terminal::TerminalView::new_deferred(
                        Default::default(),
                        Default::default(),
                        cx,
                    )
                }));
                pane.session = Some(target.clone());
                pane.terminal_cwd = Some("/fixture/folder".into());
                pane.exited = false;
            });
            let callers = shell.terminal_callers(cx);
            let caller = callers
                .iter()
                .find(|caller| caller.target == target)
                .unwrap();
            assert!(!caller.tab.remote);
            assert_eq!(caller.tab.cwd, std::path::Path::new("/fixture/folder"));
            shell.browser_revision(1, cx);
            assert!(!shell.browser.desired.callers.contains(&target.session_uid));
        });
    }

    #[tokio::test]
    async fn browser_snapshot_carries_its_originating_link_generation() {
        struct Link(std::sync::Mutex<Vec<(String, Vec<String>)>>);
        impl crate::local_agent::LocalAgentLink for Link {
            fn connect(
                &self,
                _: crate::local_agent::Hello,
            ) -> Result<crate::local_agent::Connection, String> {
                Err("fixture".into())
            }
            fn browser_ui(&self, request: BrowserUiRequest) -> Result<BrowserUiResponse, String> {
                let BrowserUiRequest::Snapshot {
                    link_generation,
                    callers,
                    ..
                } = request
                else {
                    panic!("expected snapshot")
                };
                self.0.lock().unwrap().push((link_generation, callers));
                Err("captured".into())
            }
        }
        let link = Arc::new(Link(std::sync::Mutex::new(vec![])));
        let old = Host::Agent {
            link: link.clone(),
            runtime: tokio::runtime::Handle::current(),
            push: true,
            generation: 1,
            link_generation: "old-link".into(),
        };
        let mut replacement = old.clone();
        let Host::Agent {
            link_generation,
            generation,
            ..
        } = &mut replacement;
        *link_generation = "new-link".into();
        *generation = 2;
        // The old queued host is dispatched after its replacement is installed.
        assert!(
            replacement
                .snapshot(
                    BrowserSnapshotMode::Publish,
                    Publication {
                        callers: vec!["new-caller".into()],
                        labels: HashMap::new()
                    }
                )
                .await
                .is_err()
        );
        assert!(
            old.snapshot(
                BrowserSnapshotMode::Publish,
                Publication {
                    callers: vec!["old-caller".into()],
                    labels: HashMap::new()
                }
            )
            .await
            .is_err()
        );
        assert_eq!(
            *link.0.lock().unwrap(),
            vec![
                ("new-link".into(), vec!["new-caller".into()]),
                ("old-link".into(), vec!["old-caller".into()]),
            ]
        );
    }

    #[gpui::test]
    fn tru274_w6a_bg102_server_failure_is_visible_with_controls_off(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut state = State::new(cx);
            state.available = true;
            state.action = Some(BrowserAction::Open);
            state.server_stopped("Placeholder server failure".into());
            let bar = state.bar(Colors::new(true));
            assert!(bar.hint.contains("Placeholder server failure"));
            assert!(!state.available);
            assert!(state.action.is_none());
            assert!(state.status.is_none());
        });
    }
    fn evidence(id: u64, owner: &str, target: &str, label: &str) -> BrowserEvidence {
        BrowserEvidence {
            id,
            owner: owner.into(),
            target: target.into(),
            label: label.into(),
            capture_mode: BrowserCaptureMode::Viewport,
            title: "Fixture page".into(),
            display_url: Some("https://example.com/fixture".into()),
            viewport: BrowserViewport {
                width: 800,
                height: 600,
                device_scale_factor: 1.,
                mobile: false,
            },
            captured_at: SystemTime::now(),
            console_error_count: 1,
            failed_request_count: 2,
            screenshot_png: Arc::new(vec![]),
        }
    }
    #[test]
    fn browser_evidence_pairs_same_caller_and_prefers_matching_label() {
        let captures = vec![
            evidence(1, "fixture-a", "design", "settings"),
            evidence(2, "fixture-a", "other", "other"),
            evidence(3, "fixture-b", "foreign", "settings"),
            evidence(4, "fixture-a", "implementation", "settings"),
        ];
        assert_eq!(
            paired(&captures).iter().map(|e| e.id).collect::<Vec<_>>(),
            [1, 4]
        );
    }
    #[gpui::test]
    fn browser_evidence_ignores_older_snapshot_results(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut state = State::new(cx);
            state.telemetry(BrowserTelemetrySnapshot {
                revision: 2,
                evidence: vec![evidence(2, "fixture", "design", "settings")],
                ..Default::default()
            });
            state.telemetry(BrowserTelemetrySnapshot {
                revision: 1,
                evidence: vec![evidence(1, "fixture", "older", "settings")],
                ..Default::default()
            });
            assert_eq!(state.telemetry.revision, 2);
            assert!(state.images.contains_key(&2));
            assert!(!state.images.contains_key(&1));
            // A replacement agent starts its telemetry revision from zero.
            state.source(2);
            state.telemetry(BrowserTelemetrySnapshot {
                revision: 1,
                evidence: vec![evidence(3, "chat", "new", "new")],
                ..Default::default()
            });
            assert_eq!(state.telemetry.revision, 1);
            assert!(state.images.contains_key(&3));
            assert!(!state.images.contains_key(&2));
        });
    }
    #[gpui::test]
    fn browser_bar_uses_status_busy_errors_and_agent_telemetry(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut state = State::new(cx);
            let colors = Colors::new(true);
            assert_eq!(state.bar(colors).action, None);
            state.available = true;
            assert_eq!(state.bar(colors).action, Some(BrowserAction::Open));
            state.status = Some(BrowserStatus {
                state: BrowserState::Running,
                profile_dir: "/tmp/fixture-profile".into(),
                devtools_port: None,
                process_id: None,
                target_id: None,
                active_target: None,
                detail: None,
            });
            assert_eq!(state.bar(colors).action, Some(BrowserAction::Focus));
            state.action = Some(BrowserAction::Open);
            assert_eq!(state.bar(colors).action, None);
            assert_eq!(state.bar(colors).hint, "Opening browser…");
            state.action = None;
            state.telemetry.active_agent_operation =
                Some(gitterm_browser::browser_control::BrowserOperationActivity {
                    id: 1,
                    operation: gitterm_browser::browser_control::BrowserOperation::Click,
                    started_at: SystemTime::now(),
                });
            assert!(state.bar(colors).driving);
            state.error = Some("fixture error".into());
            assert_eq!(state.bar(colors).hint, "Browser · fixture error");
            assert!(!state.bar(colors).driving);
            assert_eq!(state.bar(colors).action, Some(BrowserAction::Open));
        });
    }
    #[gpui::test]
    fn browser_bar_redraws_only_for_something_new(cx: &mut gpui::TestAppContext) {
        use gitterm_browser::browser_control::{BrowserOperation, BrowserOperationOutcome};
        cx.update(|cx| {
            let mut state = State::new(cx);
            let colors = Colors::new(true);
            state.available = true;
            assert!(state.bar_changed(colors), "never drawn");
            state.drew(&state.bar(colors));
            assert!(!state.bar_changed(colors));
            state.error = Some("fixture error".into());
            assert!(state.bar_changed(colors));
            state.error = None;
            // A finished step was drawn, then its hint ran out with no new state.
            let outcome = |finished_at| BrowserOperationOutcome {
                operation: BrowserOperation::Click,
                finished_at,
                error: None,
            };
            state.telemetry.last_agent_operation = Some(outcome(SystemTime::now()));
            state.drew(&state.bar(colors));
            assert!(!state.bar_changed(colors));
            state.telemetry.last_agent_operation =
                Some(outcome(SystemTime::now() - Duration::from_secs(3)));
            assert!(state.bar_changed(colors));
            state.drew(&state.bar(colors));
            assert!(!state.bar_changed(colors));
        });
    }
    #[gpui::test]
    fn drawing_the_bar_records_the_projected_browser(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = crate::h7_tests::fixture(cx);
        shell.update(cx, |shell, cx| {
            *shell.browser.drawn.borrow_mut() = None;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        shell.read_with(cx, |shell, cx| {
            let input = shell.chrome.bar_input(shell, cx);
            assert_eq!(shell.browser.drawn.borrow().as_ref(), Some(&input.browser));
        });
    }
    #[gpui::test]
    fn browser_evidence_blocks_background_and_escape_restores_focus(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = crate::h7_tests::fixture(cx);
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.browser.telemetry(BrowserTelemetrySnapshot {
                    evidence: vec![evidence(1, "fixture", "design", "settings")],
                    ..Default::default()
                });
                let focus = shell.focus.clone();
                focus.focus(window, cx);
                shell.browser_action(BrowserAction::Evidence, window, cx);
                assert!(shell.browser.evidence_open);
                assert!(shell.pty_blocked(cx));
                assert_eq!(
                    shell.shell_modal(window, cx),
                    Some(crate::app_menus::Modal::BrowserEvidence)
                );
                assert!(shell.browser_evidence_view(window, cx).is_some());
                assert!(!crate::app_menus::Modal::BrowserEvidence.allows("WorkspaceSelect"));
                shell.escape(&crate::app_menus::Escape, window, cx);
                assert!(!shell.browser.evidence_open);
                assert!(focus.is_focused(window));
            });
        });
    }
}
