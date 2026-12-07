//! S2 owns this state and adds launch/watchdogs impl modules.
use crate::session;

#[derive(Default)]
pub struct WorkersState {
    // S0 reserves the slice boundary; S2 supplies its runtime state.
}

impl WorkersState {
    /// `session::State` of every live worker session, for `TaskMutationFacts`
    /// (the shell's `terminal_session_states`). S2 fills it; empty until then.
    pub fn session_states(&self) -> Vec<session::State> {
        Vec::new()
    }
    /// Task-session uids whose worker is currently Working (the shell's
    /// `terminal_working_sessions`). S2 fills it; empty until then.
    pub fn working_sessions(&self) -> Vec<String> {
        Vec::new()
    }
}
