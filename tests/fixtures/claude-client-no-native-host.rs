// Compile each of these expressions through the shipped GPUI dependency graph.
use gitterm_core::{chat::runtime::Session, harness::{claude, local_launch}};

use gitterm_gpui_shell as _;

fn main() {
    let _ = Session::spawn(|_| unreachable!());
    let _ = Session::spawn_runtime(|_| unreachable!());
    let _ = claude::run_session_program;
    let _ = local_launch::resolve_claude_program;
    let _ = local_launch::local_launch;
}
