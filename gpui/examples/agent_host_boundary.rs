//! The fixture links only client APIs in a normal GPUI build. The host imports
//! compile only for the control that explicitly exposes the hosted runtime.
#![allow(unexpected_cfgs)]

#[cfg(gitterm_compile_host_imports)]
use gitterm_browser::browser_mcp::prepare_scoped_with_token;
#[cfg(gitterm_compile_host_imports)]
use gitterm_core::{
    remote::phone::phone_http::spawn_owned_on_listener, task_host::exec::WorkerTerminals,
    task_mcp::prepare_listener,
};

#[cfg(gitterm_compile_host_imports)]
pub fn host_api<W: WorkerTerminals>() {
    let _phone = spawn_owned_on_listener;
    let _task_host = std::marker::PhantomData::<W>;
    let _task_mcp = prepare_listener;
    let _browser_mcp = prepare_scoped_with_token;
}

fn main() {
    let _ = gitterm_core::remote::client::PHONE_HOST_CAPABILITY;
    #[cfg(gitterm_compile_pr_host_import)]
    let _pr_watch = gitterm_core::work::pr_watch::LivePrs::new;
}

#[cfg(gitterm_compile_task_constructor)]
pub fn task_constructor() {
    let _ = gitterm_core::task_host::TaskHost::new;
}

#[cfg(gitterm_compile_worker_constructor)]
pub fn worker_constructor() {
    let _ = gitterm_core::worker_process::WorkerProcess::new;
}

#[cfg(gitterm_compile_writable_store)]
pub fn writable_store(path: &std::path::Path) {
    let _ = gitterm_core::tasks::TaskStore::load(path);
}

#[cfg(gitterm_compile_acp_host_imports)]
pub fn acp_host_imports() {
    use gitterm_core::harness::acp::run_hosted_session_harness;
    use gitterm_core::harness::acp::run_session_harness;
    use gitterm_core::harness::acp::run_worker_session_harness;

    let _ = (
        run_hosted_session_harness,
        run_session_harness,
        run_worker_session_harness,
    );
}

#[cfg(gitterm_compile_desktop_log_server)]
use gitterm_core::log_server::{start_server, start_server_on};

#[cfg(gitterm_compile_desktop_log_server)]
pub fn desktop_log_server() {
    let _ = (start_server, start_server_on);
}

#[cfg(gitterm_compile_stage8_host_imports)]
pub fn stage8_host_imports() {
    use gitterm_core::{
        editor::{launch_command, launch_quiet_command},
        turn_snapshots::{maintain, maintain_cancellable, maintain_projected_cancellable},
    };
    let _ = (launch_command, launch_quiet_command);
    let _ = (
        maintain,
        maintain_cancellable,
        maintain_projected_cancellable,
    );
}
