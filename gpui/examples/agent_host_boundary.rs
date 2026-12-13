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
