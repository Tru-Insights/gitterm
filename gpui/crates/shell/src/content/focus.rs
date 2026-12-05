//! Return keyboard input from native child views to GPUI without disturbing
//! unrelated responders (for example a native dialog).
use gpui::Window;
use objc2::rc::Retained;
use objc2_app_kit::{NSView, NSWindow};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Who holds AppKit keyboard input when GPUI checks.
#[derive(Clone, Copy, Debug)]
enum Holder {
    Gpui,
    /// A native child (WebKit) inside the subtree being checked.
    Subtree,
    /// The window itself, or nobody: AppKit parks input here when it hides
    /// the view that held it (`setHidden` on an ancestor of the responder).
    Window,
    /// Anything else, for example a native dialog's field.
    Other,
}

fn should_reclaim(holder: Holder, from_click: bool) -> bool {
    match holder {
        Holder::Subtree => true,
        // A click on GPUI content means the user wants GPUI to type.
        Holder::Window => from_click,
        Holder::Gpui | Holder::Other => false,
    }
}

fn holder(window: &NSWindow, parent: &NSView, subtree: &NSView) -> Holder {
    let Some(responder) = window.firstResponder() else {
        return Holder::Window;
    };
    if std::ptr::eq(
        Retained::as_ptr(&responder).cast::<u8>(),
        std::ptr::from_ref(window).cast::<u8>(),
    ) {
        return Holder::Window;
    }
    match responder.downcast_ref::<NSView>() {
        Some(view) if std::ptr::eq(view, parent) => Holder::Gpui,
        Some(view) if view.isDescendantOf(subtree) => Holder::Subtree,
        _ => Holder::Other,
    }
}

fn reclaim(parent: &NSView, subtree: &NSView, from_click: bool) {
    if let Some(window) = parent.window()
        && should_reclaim(holder(&window, parent, subtree), from_click)
        && !window.makeFirstResponder(Some(parent))
    {
        window.makeFirstResponder(None);
    }
}

/// Call BEFORE hiding `subtree`: once hidden, AppKit has already moved the
/// responder to the window and the subtree check no longer matches.
pub(super) fn reclaim_from(parent: &NSView, subtree: &NSView) {
    reclaim(parent, subtree, false);
}

/// Only GPUI mouse downs reach this handler; AppKit delivers clicks in native
/// child WebViews directly to them, preserving their links and scrolling.
pub(crate) fn mouse_down(window: &Window) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: the live GPUI NSView is borrowed on the UI thread.
    if let Some(parent) = unsafe { Retained::retain(handle.ns_view.as_ptr().cast::<NSView>()) } {
        reclaim(&parent, &parent, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_native_descendants_need_first_responder_reclamation() {
        assert!(
            should_reclaim(Holder::Subtree, false),
            "WebKit child keeps typing"
        );
        assert!(should_reclaim(Holder::Subtree, true));
        assert!(
            !should_reclaim(Holder::Gpui, true),
            "GPUI already owns typing"
        );
        assert!(
            !should_reclaim(Holder::Other, true),
            "leave native dialogs alone"
        );
        assert!(!should_reclaim(Holder::Other, false));
    }

    #[test]
    fn a_click_reclaims_input_parked_on_the_window() {
        // Hiding a WebView that held input parks it on the window; tab
        // switches then left letters going nowhere until a relaunch.
        assert!(should_reclaim(Holder::Window, true));
        assert!(!should_reclaim(Holder::Window, false));
    }
}
