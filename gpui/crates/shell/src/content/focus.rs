//! Return keyboard input from native child views to GPUI without disturbing
//! unrelated responders (for example a native dialog).
use gpui::Window;
use objc2::rc::Retained;
use objc2_app_kit::NSView;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

fn should_reclaim(is_parent: bool, in_subtree: bool) -> bool {
    !is_parent && in_subtree
}

pub(super) fn reclaim_from(parent: &NSView, subtree: &NSView) {
    if let Some(window) = parent.window()
        && window.firstResponder().is_some_and(|responder| {
            responder.downcast_ref::<NSView>().is_some_and(|view| {
                should_reclaim(std::ptr::eq(view, parent), view.isDescendantOf(subtree))
            })
        })
        && !window.makeFirstResponder(Some(parent))
    {
        window.makeFirstResponder(None);
    }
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
        reclaim_from(&parent, &parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_native_descendants_need_first_responder_reclamation() {
        assert!(should_reclaim(false, true), "WebKit child keeps typing");
        assert!(!should_reclaim(true, true), "GPUI already owns typing");
        assert!(!should_reclaim(false, false), "leave native dialogs alone");
        assert!(!should_reclaim(true, false));
    }
}
