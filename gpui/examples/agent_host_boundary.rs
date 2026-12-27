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

#[cfg(gitterm_compile_stage9_host_imports)]
pub fn stage9_host_imports() {
    use gitterm_browser::{
        agent_browser::AgentBrowserEngine,
        browser_control::{
            BrowserControlService, BrowserController, gate_html_preview, html_preview_runner,
            html_preview_runner_in, is_chrome_process, preview_html, verify_profile_released,
        },
        browser_engine::BrowserEngine,
        browser_mcp::{
            BrowserMcpConnection, BrowserMcpServer, BrowserUiAdmission,
            missing_browser_caller_error, prepare, prepare_production_scoped, prepare_scoped,
            prepare_scoped_reserved,
        },
    };
    use gitterm_core::{
        attention_notifications::post_notification_script,
        codex_exec::{Libproc, Watcher},
        codex_runner::run_with,
        find::watch::Inputs,
        gh_identity::{gh_command, repository_slug_for, resolve},
        git_facts::{git_text, run_git_records},
        git_status::git_command,
        issues::fetch_round,
        merge_plan::write_atomically,
        remote::token::resolve_token_ref,
        review::collect::load_review_source,
        task_mcp::prepare_on,
    };
    let _ = (
        post_notification_script,
        gh_command,
        repository_slug_for,
        resolve,
    );
    let _ = git_text;
    let _future = run_git_records(
        std::path::Path::new("."),
        &[],
        std::time::Duration::ZERO,
        b'\n',
        |_| Ok(false),
    );
    let _ = (
        git_command,
        fetch_round,
        write_atomically,
        resolve_token_ref,
    );
    let _ = (load_review_source, prepare_on, run_with, Inputs::new);
    let _ = (Watcher::default, Libproc, AgentBrowserEngine::new);
    let _ = (
        BrowserController::launch,
        BrowserController::record_start,
        BrowserEngine::launch,
    );
    let _ = (
        BrowserMcpServer::run,
        prepare_scoped,
        prepare_scoped_reserved,
    );
    let _ = (
        html_preview_runner_in,
        html_preview_runner,
        gate_html_preview,
        is_chrome_process,
        preview_html,
        verify_profile_released,
        prepare_production_scoped,
        missing_browser_caller_error,
    );
    let _ = |path: &std::path::Path| prepare(path, "host-probe", "host-probe");
    let _ = std::marker::PhantomData::<(
        BrowserControlService,
        BrowserMcpConnection,
        BrowserUiAdmission,
    )>;
}

#[cfg(gitterm_compile_stage9_state_lock)]
pub fn stage9_state_lock() {
    use gitterm_core::state_lock::StateLock;
    let _ = (
        StateLock::acquire,
        StateLock::acquire_named,
        StateLock::acquire_named_in_existing_root,
        StateLock::try_acquire,
        StateLock::try_acquire_shared_in_existing_root,
    );
}

#[cfg(gitterm_compile_stage9_atomic_writer)]
pub fn stage9_atomic_writer() {
    let _ = gitterm_core::atomic_file::write_atomically;
    let _ = gitterm_core::atomic_file::replace_file_atomically;
}

#[cfg(gitterm_compile_stage9_layout_writer)]
pub fn stage9_layout_writer() {
    let _ = gitterm_core::preview::Preview::claim_writer;
    let _ = gitterm_core::preview::WriterLease::replace_layout;
}

#[cfg(gitterm_compile_stage9_preview_fixtures)]
pub fn stage9_preview_fixtures() {
    use gitterm_core::preview::service::ServiceContext;
    let _ = |preview| ServiceContext::fixture_launch(preview, Vec::new());
    let _ = ServiceContext::recheck_git_work_trees;
}

#[cfg(gitterm_compile_stage9_store_imports)]
pub fn stage9_store_imports() {
    use gitterm_core::{
        guidelines::{launch_instructions, save_settings, write_launch_file},
        settings::save_to,
        workspace_config::create_work_folder,
        workspace_document::{commit, commit_for_shutdown},
    };
    let _ = (
        launch_instructions,
        save_settings,
        write_launch_file,
        create_work_folder,
    );
    let _ = (commit::<String>, commit_for_shutdown::<String>);
    let _ = |root, settings: &gitterm_core::settings::DesktopSettings| save_to(root, settings);
}

#[cfg(gitterm_compile_stage9_store_methods)]
pub fn stage9_store_methods() {
    use gitterm_core::desktop_store::DesktopStore;
    let _ = (
        DesktopStore::open_desktop,
        DesktopStore::open,
        DesktopStore::with_lock,
        DesktopStore::pr_control,
        DesktopStore::save_plan_limits,
        DesktopStore::save_settings,
    );
}
