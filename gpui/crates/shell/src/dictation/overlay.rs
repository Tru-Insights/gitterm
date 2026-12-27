//! The indicator occupies a slot in the strip but paints beside the Shell
//! view. GPUI invalidates all ancestors of a notified entity.
use super::*;
use std::cell::Cell;

const SLOT_WIDTH: f32 = 84.;
const SLOT_HEIGHT: f32 = 17.;

#[derive(Clone, Debug, Default)]
pub(crate) struct Anchor(Rc<Position>);

#[derive(Debug, Default)]
struct Position {
    slot: Cell<Option<gpui::Bounds<gpui::Pixels>>>,
    #[cfg(feature = "stt")]
    anchor: Cell<Option<gpui::Bounds<gpui::Pixels>>>,
    #[cfg(feature = "stt")]
    painted: Cell<bool>,
}

impl Anchor {
    pub(crate) fn slot(&self) -> impl IntoElement + use<> {
        let position = self.0.clone();
        gpui::canvas(
            move |bounds, _, _| position.slot.set(Some(bounds)),
            |_, (), _, _| {},
        )
        .w(px(SLOT_WIDTH))
        .h(px(SLOT_HEIGHT))
        .flex_none()
    }
    #[cfg(feature = "stt")]
    pub(super) fn visible(&self) -> bool {
        self.0.anchor.get().is_some()
    }

    #[cfg(feature = "stt")]
    fn place(&self, covered: bool) -> Option<gpui::Bounds<gpui::Pixels>> {
        // The strip can be cached as a sheet closes. Retain the slot's layout
        // measurement, but clear the interactive anchor while it is covered.
        let anchor = if covered { None } else { self.0.slot.get() };
        self.0.anchor.set(anchor);
        anchor
    }
}

#[cfg(feature = "stt")]
pub(super) fn mount(shell: Entity<Shell>, cx: &mut App) -> gpui::AnyView {
    if !chat::policy::is_live(cx) {
        return shell.into();
    }
    let indicator = shell.read(cx).dictation.indicator_view();
    let position = shell.read(cx).dictation.position();
    cx.new(|_| ShellView {
        shell,
        indicator,
        position,
    })
    .into()
}

#[cfg(feature = "stt")]
struct ShellView {
    shell: Entity<Shell>,
    indicator: gpui::AnyView,
    position: Anchor,
}

#[cfg(feature = "stt")]
impl Render for ShellView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(
                self.shell
                    .clone()
                    .cached(gpui::StyleRefinement::default().size_full()),
            )
            .child(Overlay {
                shell: self.shell.clone(),
                position: self.position.clone(),
                indicator: self.indicator.clone(),
            })
    }
}

#[cfg(all(test, feature = "stt"))]
pub(super) fn shell(view: &gpui::AnyView, cx: &App) -> Option<Entity<Shell>> {
    view.clone()
        .downcast::<ShellView>()
        .ok()
        .map(|view| view.read(cx).shell.clone())
}

#[cfg(feature = "stt")]
struct Overlay {
    shell: Entity<Shell>,
    position: Anchor,
    indicator: gpui::AnyView,
}

#[cfg(feature = "stt")]
impl gpui::Element for Overlay {
    type RequestLayoutState = ();
    type PrepaintState = Option<gpui::AnyElement>;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (gpui::LayoutId, ()) {
        (window.request_layout(gpui::Style::default(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: gpui::Bounds<gpui::Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let covered =
            Shell::dictation_target_covered(&self.shell, self.position.0.painted.get(), window, cx);
        let bounds = self.position.place(covered)?;
        let style = gpui::StyleRefinement::default()
            .w(bounds.size.width)
            .h(bounds.size.height)
            .overflow_hidden();
        let mut indicator = self.indicator.clone().cached(style).into_any_element();
        indicator.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
        Some(indicator)
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: gpui::Bounds<gpui::Pixels>,
        _: &mut (),
        element: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.position.0.painted.set(true);
        if let Some(element) = element {
            element.paint(window, cx);
        }
    }
}
