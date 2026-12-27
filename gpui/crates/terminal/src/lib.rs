mod agent;
#[cfg(all(test, unix))]
mod agent_pty_benchmark;
mod backend;
mod clipboard;
mod colors;
mod events;
mod glyphs;
mod input;
mod launch;
mod mouse;
#[cfg(all(unix, any(test, feature = "test-local-pty")))]
mod pty;
pub mod render;
mod reports;
mod services;
mod session;
mod settings;
#[cfg(test)]
mod test_support;
mod view;

pub use agent::{AgentTerminal, AgentTerminalSource};
pub use backend::{Backend, Command, LinkAction, MouseButton, RenderableContent, SearchMatch};
pub use colors::ColorPalette;
pub use events::{Action, PendingEvents, SessionState};
pub use launch::{TerminalLaunch, kill_process_group};
pub use services::{JobState, SearchResults, ServiceError, ServiceJob};
pub use settings::{BackendSettings, LayoutSize};
pub use view::{InputGate, TerminalConfig, TerminalView};

#[cfg(test)]
mod launch_tests;

#[cfg(test)]
mod tool_tests;

#[cfg(test)]
#[path = "../../../test_app.rs"]
mod test_app;

/// Shutdown authority backed by the terminal's actual unreaped child.
#[cfg(unix)]
pub type TerminalProcessGroup =
    std::sync::Arc<gitterm_core::worker_process::OwnedProcessGroup<std::process::Child>>;

pub use events::LaunchLocation;
