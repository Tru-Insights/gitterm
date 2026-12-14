//! The desktop can consume agent PTYs without linking the local PTY fixture API.
#![allow(unexpected_cfgs)]

fn main() {
    let _ = gitterm_terminal::Backend::agent_terminal;

    #[cfg(gitterm_compile_local_pty)]
    {
        let _ = gitterm_terminal::Backend::new;
        let _ = gitterm_terminal::Backend::new_deferred;
        let _ = gitterm_terminal::TerminalLaunch::start;
        let _ = gitterm_terminal::TerminalView::launch;
        let _ = gitterm_terminal::TerminalView::new_deferred;
    }
}
