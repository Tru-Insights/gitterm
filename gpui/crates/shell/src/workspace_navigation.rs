//! Workspace slide presentation.
use super::*;
use gitterm_core::workspace::{self, slide::Slide};
use gpui::{RenderOnce, WeakEntity};

#[derive(Default)]
struct SlideViewport {
    slide: Slide,
    width: f32,
}

#[derive(gpui::IntoElement)]
pub(super) struct WorkspaceSlide {
    pub shell: WeakEntity<Shell>,
    pub panels: HashMap<WorkspaceId, gpui::Stateful<gpui::Div>>,
}
impl RenderOnce for WorkspaceSlide {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut contents = self.panels;
        let viewport =
            window.use_keyed_state("workspace-slide-state", cx, |_, _| SlideViewport::default());
        let Some(shell) = self.shell.upgrade() else {
            return div();
        };
        let host = shell.read(cx);
        let input = host.chrome.bar_input(host, cx);
        let chips: Vec<_> = input
            .workspaces
            .iter()
            .map(|w| w.placement.clone())
            .collect();
        let active = input
            .workspaces
            .iter()
            .position(|w| Some(w.id) == input.active)
            .unwrap_or(0);
        let from = viewport
            .read(cx)
            .slide
            .pinned_from(input.active.map(|id| id.token()).unwrap_or(0))
            .and_then(|id| input.workspaces.iter().position(|w| w.id.token() == id));
        let order = workspace::slide_order(&chips, active, from, input.repos_on_bar);
        let position = order.iter().position(|&i| i == active).unwrap_or(0);
        let selected = input.active.map(|id| id.token()).unwrap_or(0);
        let width = viewport.read(cx).width;
        let was_moving = viewport.read(cx).slide.moving();
        let now = Instant::now();
        #[cfg(test)]
        let now = SLIDE_TIME.get().unwrap_or(now);
        viewport.update(cx, |viewport, _| {
            viewport.slide.sync(selected, position, width, now);
            viewport.slide.tick(position, now);
        });
        #[cfg(test)]
        cx.set_global(SlideProbe(viewport.downgrade()));
        let offset = viewport.read(cx).slide.offset;
        let moving = viewport.read(cx).slide.moving();
        // The window tracks this viewport's reads. Animate it without notifying
        // Shell: that would invalidate every chrome region on every frame.
        if moving || was_moving {
            let tick = viewport.clone();
            window.on_next_frame(move |_, cx| tick.update(cx, |_, cx| cx.notify()));
        }
        let mut panels = div().relative().size_full().overflow_hidden();
        if moving {
            for (pos, &index) in order.iter().enumerate() {
                let id = input.workspaces[index].id;
                let content = if pos.abs_diff(position) <= 1 {
                    contents.remove(&id)
                } else {
                    None
                };
                panels = panels.child(
                    div()
                        .id(("workspace-slide-panel", id.token()))
                        .debug_selector(move || format!("workspace-slide-panel-{}", id.token()))
                        .bg(rgb(Palette::current(cx).base))
                        .absolute()
                        .left(px(pos as f32 * width - offset))
                        .top_0()
                        .w(px(width))
                        .h_full()
                        .overflow_hidden()
                        .children(content),
                );
            }
        } else if let Some(id) = input.active {
            panels = panels.child(
                div()
                    .id(("workspace-slide-panel", id.token()))
                    .debug_selector(move || format!("workspace-slide-panel-{}", id.token()))
                    .size_full()
                    .overflow_hidden()
                    .children(contents.remove(&id)),
            );
        }
        let weak = self.shell;
        panels.child(
            gpui::canvas(
                move |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
                move |bounds, _hitbox, window, cx| {
                    let measured = f32::from(bounds.size.width);
                    if viewport.read(cx).width != measured {
                        viewport.update(cx, |state, _| state.width = measured);
                        _ = weak.update(cx, |_, cx| cx.notify());
                    }
                    let count = order.len();
                    let peek_state = viewport.clone();
                    let peek_shell = weak.clone();
                    window.on_mouse_event(
                        move |event: &gpui::MouseMoveEvent, phase, window, cx| {
                            if phase == gpui::DispatchPhase::Capture {
                                let peek = if bounds.contains(&event.position) {
                                    workspace::slide::edge_peek(
                                        f32::from(event.position.x - bounds.origin.x),
                                        measured,
                                        position,
                                        count,
                                    )
                                } else {
                                    (false, false)
                                };
                                if peek_state.read(cx).slide.peek != peek {
                                    peek_state.update(cx, |state, _| state.slide.peek = peek);
                                    _ = peek_shell.update(cx, |_, cx| cx.notify());
                                }
                            }
                            let _ = window;
                        },
                    );
                },
            )
            .absolute()
            .inset_0(),
        )
    }
}

impl Shell {
    pub(super) fn slide_workspace_content(
        &self,
        state: &WorkspaceDock,
        active_workspace: bool,
        cx: &App,
    ) -> gpui::Stateful<gpui::Div> {
        if active_workspace
            && self.selected_task.is_some()
            && let Some(panel) = &self.task_panel
            && state
                .active_session
                .and_then(|id| self.session_task(id, cx))
                .is_none()
        {
            return div()
                .id("task-overview-host")
                .flex_1()
                .h_full()
                .child(task_panel::overview_view(panel, self.task_inputs(cx), cx));
        }
        #[cfg(test)]
        if self.dock_fixture {
            return div()
                .id("dock-fixture")
                .flex_1()
                .min_w_0()
                .h_full()
                .child(state.dock.clone());
        }
        if state.active_session.is_none() {
            return div()
                .id("session-content")
                .debug_selector(|| "session-content".into())
                .flex_1()
                .min_w_0()
                .h_full();
        }
        let selected = self
            .content
            .read(cx)
            .selected
            .as_ref()
            .and_then(|id| state.panes.get(id));
        let bottom = bottom_pane_ids(state, cx);
        let active = state.active_session.map(session_pane_id);
        let pane = selected
            .or_else(|| {
                active
                    .as_ref()
                    .filter(|id| pane_id_visible(state, id, cx) && !bottom.contains(id))
                    .and_then(|id| state.panes.get(id))
            })
            .or_else(|| {
                state
                    .panes
                    .iter()
                    .find(|(id, _)| {
                        !id.ends_with("-git")
                            && !id.ends_with("-files")
                            && pane_id_visible(state, id, cx)
                            && !bottom.contains(id)
                    })
                    .map(|(_, pane)| pane)
            });
        div()
            .id("session-content")
            .debug_selector(|| "session-content".into())
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .when(
                pane.is_some_and(|pane| {
                    matches!(
                        pane.read(cx).content,
                        pane::PaneContent::Chat(_) | pane::PaneContent::PreviewChat(_)
                    )
                }),
                |pane| pane.font_family(".SystemUIFont"),
            )
            .when(
                pane.is_some_and(|p| matches!(p.read(cx).content, pane::PaneContent::Terminal(_))),
                |host| {
                    host.capture_any_mouse_down(|event, _, cx| {
                        if event.button == gpui::MouseButton::Right {
                            cx.stop_propagation();
                        }
                    })
                    .capture_any_mouse_up(|event, _, cx| {
                        if event.button == gpui::MouseButton::Right {
                            cx.stop_propagation();
                        }
                    })
                },
            )
            .children(pane.cloned())
    }
}

#[cfg(test)]
thread_local! {
    static SLIDE_TIME: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}
#[cfg(test)]
pub(super) struct SlideClock;
#[cfg(test)]
impl SlideClock {
    pub(super) fn new() -> Self {
        SLIDE_TIME.set(Some(Instant::now()));
        Self
    }
    pub(super) fn advance(&self, elapsed: std::time::Duration, cx: &mut gpui::VisualTestContext) {
        SLIDE_TIME.set(Some(SLIDE_TIME.get().unwrap() + elapsed));
        cx.read(|cx| {
            assert!(
                cx.global::<SlideProbe>()
                    .0
                    .upgrade()
                    .unwrap()
                    .read(cx)
                    .slide
                    .moving()
            )
        });
    }
}
#[cfg(test)]
impl Drop for SlideClock {
    fn drop(&mut self) {
        SLIDE_TIME.set(None);
    }
}

/// Finish the real slide state before headless interaction tests target controls.
#[cfg(test)]
pub(super) fn settle_slide(cx: &mut gpui::VisualTestContext, position: usize) {
    cx.update(|_, cx| {
        let viewport = cx.global::<SlideProbe>().0.upgrade().unwrap();
        viewport.update(cx, |state, cx| {
            let now = Instant::now();
            state
                .slide
                .tick(position, now + std::time::Duration::from_secs(1));
            state
                .slide
                .tick(position, now + std::time::Duration::from_secs(2));
            cx.notify();
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}

#[cfg(test)]
struct SlideProbe(WeakEntity<SlideViewport>);
#[cfg(test)]
impl gpui::Global for SlideProbe {}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    fn draw(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn horizontal_scroll_keeps_workspace_and_edge_peek_updates(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = h6_tests::sample(cx);
        let bounds = cx.debug_bounds("workspace-slide-host").unwrap();
        cx.simulate_mouse_move(bounds.center(), None, gpui::Modifiers::none());
        draw(cx);
        cx.read(|cx| {
            assert_eq!(
                cx.global::<SlideProbe>()
                    .0
                    .upgrade()
                    .unwrap()
                    .read(cx)
                    .width,
                f32::from(bounds.size.width)
            )
        });
        let first = cx.read(|cx| shell.read(cx).active_workspace(cx));
        cx.simulate_event(gpui::ScrollEvent {
            position: bounds.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(-bounds.size.width, px(0.))),
            touch_phase: gpui::TouchPhase::Moved,
            ..Default::default()
        });
        draw(cx);
        cx.read(|cx| {
            assert_eq!(shell.read(cx).active_workspace(cx), first);
            let viewport = cx.global::<SlideProbe>().0.upgrade().unwrap();
            assert!(!viewport.read(cx).slide.moving());
        });
        // Still on the first workspace, so only the right edge has a
        // neighbour to peek at.
        cx.simulate_mouse_move(
            gpui::point(bounds.origin.x + px(29.), bounds.center().y),
            None,
            gpui::Modifiers::none(),
        );
        draw(cx);
        cx.read(|cx| {
            let viewport = cx.global::<SlideProbe>().0.upgrade().unwrap();
            assert_eq!(viewport.read(cx).slide.peek, (false, false));
        });
        cx.simulate_mouse_move(
            gpui::point(
                bounds.origin.x + bounds.size.width - px(29.),
                bounds.center().y,
            ),
            None,
            gpui::Modifiers::none(),
        );
        draw(cx);
        cx.read(|cx| {
            let viewport = cx.global::<SlideProbe>().0.upgrade().unwrap();
            assert_eq!(viewport.read(cx).slide.peek, (false, true));
        });
        cx.simulate_mouse_move(
            gpui::point(
                bounds.origin.x + bounds.size.width - px(30.),
                bounds.center().y,
            ),
            None,
            gpui::Modifiers::none(),
        );
        draw(cx);
        cx.read(|cx| {
            let viewport = cx.global::<SlideProbe>().0.upgrade().unwrap();
            assert_eq!(viewport.read(cx).slide.peek, (false, false));
        });
    }

    /// Puts the strip part-way to the next workspace, as an animated
    /// selection passes through. Swipes no longer move it (Tracey 2026-12-03).
    /// Keep the clock frozen while inspecting the mid-slide frame.
    fn scroll_panel(
        cx: &mut VisualTestContext,
        shell: &Entity<Shell>,
        fraction: f32,
    ) -> SlideClock {
        let clock = SlideClock::new();
        let now = SLIDE_TIME.get().unwrap();
        let bounds = cx.debug_bounds("workspace-slide-host").unwrap();
        cx.update(|_, cx| {
            let count = shell.read(cx).workspaces.len();
            let viewport = cx.global::<SlideProbe>().0.upgrade().unwrap();
            viewport.update(cx, |state, cx| {
                state
                    .slide
                    .scroll(f32::from(bounds.size.width) * fraction, count, now);
                cx.notify();
            });
        });
        draw(cx);
        clock
    }

    fn assert_x(cx: &mut VisualTestContext, selector: &'static str, expected: gpui::Pixels) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing {selector}"));
        assert!(
            (f32::from(bounds.origin.x - expected)).abs() < 1.,
            "{selector}: {bounds:?}, expected x {expected:?}"
        );
    }

    #[gpui::test]
    fn workspace_slide_open_sidebar_and_neighbour_are_inside_strip_mid_slide_and_settled(
        cx: &mut TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = h6_tests::sample(cx);
        cx.update(|_, cx| {
            shell.update(cx, |shell, cx| {
                for (index, state) in shell.workspaces.iter_mut().enumerate() {
                    state.store.regions.sidebar_collapsed = false;
                    state.store.regions.sidebar_mode = SidebarMode::Files;
                    state.store.regions.sidebar_width = 240. + index as f32 * 40.;
                }
                cx.notify();
            })
        });
        draw(cx);
        let host = cx.debug_bounds("workspace-slide-host").unwrap();
        let sidebar = cx.debug_bounds("sidebar").unwrap();
        let divider = cx.debug_bounds("sidebar-divider").unwrap();
        let main = cx.debug_bounds("workspace-main-1").unwrap();
        let fixed = [
            "pstrip-spine",
            "pstrip-session-strip",
            "pstrip-workspace-bar",
        ]
        .map(|selector| (selector, cx.debug_bounds(selector).unwrap()));
        assert_eq!(sidebar.origin.x, host.origin.x);
        assert_eq!(sidebar.size.width, px(240.));
        assert_eq!(main.origin.x, divider.right());
        assert!(cx.debug_bounds("workspace-sidebar-2").is_none());
        let clock = scroll_panel(cx, &shell, 0.25);
        let shift = host.size.width * 0.25;
        assert_x(cx, "sidebar", sidebar.origin.x - shift);
        assert_x(cx, "sidebar-divider", divider.origin.x - shift);
        assert_x(cx, "workspace-main-1", main.origin.x - shift);
        assert_x(
            cx,
            "workspace-sidebar-2",
            host.origin.x + host.size.width - shift,
        );
        assert_eq!(
            cx.debug_bounds("workspace-sidebar-2").unwrap().size.width,
            px(280.)
        );
        assert_x(
            cx,
            "workspace-main-2",
            host.origin.x + host.size.width - shift + px(284.),
        );
        assert!(
            cx.debug_bounds("workspace-sidebar-3").is_none(),
            "distant panels are placeholders"
        );
        for (selector, bounds) in fixed {
            assert_eq!(
                cx.debug_bounds(selector).unwrap(),
                bounds,
                "{selector} stays outside the strip"
            );
        }
        drop(clock);
        settle_slide(cx, 0);
        assert_x(cx, "sidebar", sidebar.origin.x);
        assert_x(cx, "sidebar-divider", divider.origin.x);
        assert_x(cx, "workspace-main-1", main.origin.x);
        assert!(cx.debug_bounds("workspace-sidebar-2").is_none());
    }

    #[gpui::test]
    fn workspace_slide_open_viewer_and_neighbour_are_inside_strip_mid_slide_and_settled(
        cx: &mut TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        cx.update(install_app_menus);
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let source = root.path().join("iced");
        let work = root.path().join("work");
        let neighbour = root.path().join("neighbour");
        for dir in [&source, &work, &neighbour] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(work.join("file.txt"), "placeholder viewer text").unwrap();
        std::fs::write(source.join("workspaces.json"), serde_json::json!({
            "active_workspace": 0,
            "workspaces": [
                {"name":"Work", "abbrev":"W", "color":"blue", "dir":work, "repos":[work], "tabs":[]},
                {"name":"Neighbour", "abbrev":"N", "color":"green", "dir":neighbour, "repos":[neighbour], "tabs":[]}
            ]
        }).to_string()).unwrap();
        let mut store = preview::tests::guarded_store(&root.path().join("preview"));
        let model = workspace_config::load_iced_workspaces_from(&mut store, &source);
        let layout = store.guard.as_ref().unwrap().preview().layout();
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
            Shell::with_owner(
                Rc::new(data::LocalData(owner.clone())),
                owner,
                &layout,
                true,
                window,
                cx,
            )
            .unwrap()
        });
        cx.simulate_resize(size(px(1400.), px(800.)));
        draw(cx);
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_file_viewer(
                    &FileOpen {
                        workspace: WorkspaceId::fixture(1),
                        path: root.path().join("work/file.txt"),
                        changed: None,
                        from_files: true,
                    },
                    window,
                    cx,
                );
                cx.notify();
            })
        });
        draw(cx);
        settle_slide(cx, 0);
        let host = cx.debug_bounds("workspace-slide-host").unwrap();
        let close = cx.debug_bounds("close-file-viewer").unwrap();
        let main = cx.debug_bounds("workspace-main-1").unwrap();
        let clock = scroll_panel(cx, &shell, 0.25);
        assert_x(
            cx,
            "close-file-viewer",
            close.origin.x - host.size.width * 0.25,
        );
        assert_x(
            cx,
            "workspace-main-1",
            main.origin.x - host.size.width * 0.25,
        );
        assert_x(
            cx,
            "workspace-sidebar-2",
            host.origin.x + host.size.width * 0.75,
        );
        drop(clock);
        settle_slide(cx, 0);
        assert_x(cx, "close-file-viewer", close.origin.x);
        assert_x(cx, "workspace-main-1", main.origin.x);
        assert!(cx.debug_bounds("workspace-sidebar-2").is_none());
        // The same retained viewer is rendered when it belongs to the outgoing
        // neighbour once the next workspace is selected mid-slide.
        let clock = scroll_panel(cx, &shell, 0.75);
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.select_workspace_id(WorkspaceId::fixture(2), window, cx)
            })
        });
        draw(cx);
        cx.read(|cx| {
            assert_eq!(
                shell.read(cx).active_workspace(cx),
                Some(WorkspaceId::fixture(2))
            )
        });
        assert_x(
            cx,
            "close-file-viewer",
            close.origin.x - host.size.width * 0.75,
        );
        drop(clock);
        settle_slide(cx, 1);
        assert!(cx.debug_bounds("close-file-viewer").is_none());
        assert_x(cx, "sidebar", host.origin.x);
    }

    #[gpui::test]
    fn retired_pi_debug_shortcut_leaves_the_workspace_alone(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = h6_tests::sample(cx);
        let before = cx.read(|cx| shell.read(cx).active(cx).sessions.len());
        cx.simulate_keystrokes("cmd-shift-g");
        draw(cx);
        cx.read(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.active(cx).sessions.len(), before);
            assert!(shell.owner.read(cx).error.is_none());
        });
    }
}
