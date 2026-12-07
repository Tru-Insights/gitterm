//! Sibling cache boundaries: dirty composer descendants cannot invalidate chrome.
//!
//! Invalidation inputs (Shell::observe_self compares the retained input revisions):
//! - Catalog/order/placement/name/color, active workspace/tab, task selection:
//!   owner observer and Shell navigation/session/park actions.
//! - Tab title/input/running/reason/pending: pane observers and
//!   sync_notification_panes' ChatPane observer (also for hidden chats).
//! - Task attention/lifecycle/title/timestamp/location, worker reports and tab
//!   task identity: host observer, sidebar roster observer, saved-facts completion.
//! - Woke badges: owner state updates. Pulse: its dedicated three-view event.
//! - Usage open/limits/badge: toggle_usage and sync_usage (including host limits).
//! - Theme/typography: Theme global observer. Bounds/text style: GPUI cache key.
//! - Waiting age and time-dependent usage tooltip: the existing 5s Shell poll,
//!   publishing only when the displayed text changes.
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
    TaskRail,
}
struct ChromeView {
    shell: gpui::WeakEntity<Shell>,
    region: Region,
}
impl Render for ChromeView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.shell
            .update(cx, |shell, cx| match self.region {
                Region::Spine => shell.spine(cx).into_any_element(),
                Region::Strip => shell.session_strip(cx).into_any_element(),
                Region::Bar => shell.workspace_bar(cx).into_any_element(),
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
struct SpineClock {
    sampled_at: std::time::SystemTime,
    waiting: Vec<std::time::Duration>,
    ages: Vec<String>,
    usage_hint: String,
}
fn clock_now() -> std::time::SystemTime {
    #[cfg(test)]
    if let Some(now) = crate::typing_redraw_tests::NOW.get() {
        return now;
    }
    std::time::SystemTime::now()
}
pub(super) struct Chrome {
    spine: Entity<ChromeView>,
    strip: Entity<ChromeView>,
    bar: Entity<ChromeView>,
    task_rail: Entity<ChromeView>,
    bar_input: RefCell<Option<Rc<workspace_bar::Input>>>,
    task_input: RefCell<Option<Rc<task_panel::Inputs>>>,
    task_rail_visible: std::cell::Cell<bool>,
    spine_clock: RefCell<Option<SpineClock>>,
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
            task_rail: view(Region::TaskRail),
            bar_input: RefCell::new(None),
            task_input: RefCell::new(None),
            task_rail_visible: std::cell::Cell::new(false),
            spine_clock: RefCell::new(None),
        }
    }
    /// Changed Shell inputs cover catalog/order/color, selection, task and
    /// worker snapshots, pane attention/title/running state and usage.
    pub(super) fn invalidate(&self, cx: &mut App) {
        self.invalidate_task_rail(cx);
        self.invalidate_pulse(cx);
    }
    /// Only these three views read the attention phase. Navigation shares the
    /// bar input, so discard it even if the bar has not painted yet.
    pub(super) fn invalidate_pulse(&self, cx: &mut App) {
        self.bar_input.borrow_mut().take();
        for view in [&self.spine, &self.strip, &self.bar] {
            view.update(cx, |_, cx| cx.notify());
        }
    }
    pub(super) fn invalidate_task_rail(&self, cx: &mut App) {
        self.task_input.borrow_mut().take();
        if self.task_rail_visible.get() {
            self.task_rail.update(cx, |_, cx| cx.notify());
        }
    }
    pub(super) fn set_task_rail_visible(&self, visible: bool, cx: &mut App) {
        if self.task_rail_visible.replace(visible) != visible && visible {
            self.invalidate_task_rail(cx);
        }
    }
    pub(super) fn bar_input(&self, shell: &Shell, cx: &App) -> Rc<workspace_bar::Input> {
        self.bar_input
            .borrow_mut()
            .get_or_insert_with(|| Rc::new(shell.bar_input(cx)))
            .clone()
    }
    fn task_input(&self, shell: &Shell, cx: &App) -> Rc<task_panel::Inputs> {
        self.task_input
            .borrow_mut()
            .get_or_insert_with(|| Rc::new(shell.task_inputs(cx)))
            .clone()
    }
    pub(super) fn record_spine_clock(&self, input: &spine::Input) {
        self.spine_clock.replace(Some(SpineClock {
            sampled_at: clock_now(),
            waiting: input.attention.iter().map(|row| row.waiting).collect(),
            ages: input
                .attention
                .iter()
                .map(|row| spine::age(row.waiting))
                .collect(),
            usage_hint: input.usage_hint.clone(),
        }));
    }
    pub(super) fn tick(&self, shell: &Shell, cx: &mut App) {
        let changed = self.spine_clock.borrow().as_ref().is_some_and(|clock| {
            let elapsed = clock_now()
                .duration_since(clock.sampled_at)
                .unwrap_or_default();
            let age_changed = clock
                .waiting
                .iter()
                .zip(&clock.ages)
                .any(|(waiting, age)| spine::age(*waiting + elapsed) != *age);
            let limits = cx
                .try_global::<task_host::GpuiTaskHost>()
                .and_then(|host| host.0.read(cx).chrome_plan_limits())
                .unwrap_or(&shell.usage_input.plan_limits);
            age_changed
                || clock.usage_hint
                    != gitterm_core::plan_limits::usage_tooltip(
                        limits,
                        chrono::Utc::now().timestamp(),
                        &chrono::Local,
                    )
        });
        if changed {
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
