//! Sibling cache boundaries: dirty composer descendants cannot invalidate chrome.
//!
//! Invalidation inputs (all state notifications fan out through Shell::observe_self):
//! - Catalog/order/placement/name/color, active workspace/tab, task selection:
//!   owner observer and Shell navigation/session/park actions.
//! - Tab title/input/running/reason/pending: pane observers and
//!   sync_notification_panes' ChatPane observer (also for hidden chats).
//! - Task attention/lifecycle/title/timestamp/location, worker reports and tab
//!   task identity: host observer, sidebar roster observer, saved-facts completion.
//! - Woke badges, pulse: owner notifications; pulse uses its dedicated three-view event.
//! - Usage open/limits/badge: toggle_usage and sync_usage (including host limits).
//! - Theme/typography: Theme global observer. Bounds/text style: GPUI cache key.
//! - Waiting age and time-dependent usage tooltip: the existing 5s Shell poll.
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
pub(super) struct Chrome {
    spine: Entity<ChromeView>,
    strip: Entity<ChromeView>,
    bar: Entity<ChromeView>,
    task_rail: Entity<ChromeView>,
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
            task_rail: view(Region::TaskRail),
            bar_input: RefCell::new(None),
            task_input: RefCell::new(None),
            task_rail_visible: std::cell::Cell::new(false),
        }
    }
    /// Shell's state notifications cover catalog/order/color, selection, task and
    /// worker snapshots, pane attention/title/running state, usage and pulse.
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
    pub(super) fn tick(&self, cx: &mut App) {
        #[cfg(test)]
        crate::idle_redraw_tests::SPINE_CLOCK_TICKS
            .set(crate::idle_redraw_tests::SPINE_CLOCK_TICKS.get() + 1);
        self.spine.update(cx, |_, cx| cx.notify());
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
