//! Compatibility exports for the shared chat display model.
pub use gitterm_core::chat::transcript_model::interactions::*;

/// The host's answer to a [`DismissRequest`]: the notice to show. Without a
/// gate the view shows the preview notice itself.
#[cfg(target_os = "macos")]
pub type DismissGate = std::rc::Rc<dyn Fn(&DismissRequest, &gpui::App) -> String>;
