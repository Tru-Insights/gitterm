#!/bin/bash
# Use the shipped GPUI features, then enable the host APIs as a control.
set -euo pipefail
cd "$(dirname "$0")/.."
fixture=(--manifest-path gpui/Cargo.toml --locked -p gitterm-gpui --example agent_host_boundary)
log=$(mktemp)
trap 'rm -f "$log"' EXIT
scripts/cargo.sh check "${fixture[@]}"

reject_host_apis() {
    local probe=$1
    shift
    if scripts/cargo.sh rustc "${fixture[@]}" -- --cfg "$probe" >"$log" 2>&1; then
        echo "GPUI can compile agent-only host APIs ($probe)" >&2
        exit 1
    fi
    for diagnostic in "$@"; do
        if ! grep -Fq "$diagnostic" "$log"; then
            cat "$log" >&2
            exit 1
        fi
    done
}

reject_host_apis gitterm_compile_host_imports \
    'no `prepare_scoped_with_token` in `browser_mcp`' \
    'could not find `phone` in `remote`' 'could not find `exec` in `task_host`' \
    'no `prepare_listener` in `task_mcp`'
# Rust stops before checking inherent methods when another import fails.
reject_host_apis gitterm_compile_pr_host_import \
    'error[E0433]' 'could not find `LivePrs` in `pr_watch`'
reject_host_apis gitterm_compile_task_constructor \
    'error[E0599]' 'named `new` found for struct `TaskHost`'
reject_host_apis gitterm_compile_worker_constructor \
    'error[E0599]' 'named `new` found for struct `WorkerProcess`'
reject_host_apis gitterm_compile_writable_store \
    'error[E0599]' 'named `load` found for struct `TaskStore`'
# Test the actual desktop graph. The shell's dev-only Find fixture links the
# agent, so the shell's doctest graph legitimately exposes these ACP functions.
reject_host_apis gitterm_compile_acp_host_imports \
    'no `run_hosted_session_harness` in `harness::acp`' \
    'no `run_session_harness` in `harness::acp`' \
    'no `run_worker_session_harness` in `harness::acp`'
reject_host_apis gitterm_compile_desktop_log_server 'could not find `log_server` in `gitterm_core`'
reject_host_apis gitterm_compile_stage8_host_imports \
    'no `launch_command` in `editor`' 'no `launch_quiet_command` in `editor`' \
    'no `maintain` in `turn_snapshots`' 'no `maintain_cancellable` in `turn_snapshots`' \
    'no `maintain_projected_cancellable` in `turn_snapshots`'
# Rust caps inline labels in a grouped import error. The primary diagnostic
# still names every unresolved import.
reject_host_apis gitterm_compile_stage9_host_imports 'error[E0432]' \
    '`gitterm_browser::agent_browser`' '`gitterm_browser::browser_control::BrowserController`' \
    '`gitterm_browser::browser_control::html_preview_runner_in`' '`gitterm_browser::browser_engine`' \
    '`gitterm_browser::browser_mcp::prepare_scoped`' '`gitterm_browser::browser_mcp::prepare_scoped_reserved`' \
    '`gitterm_browser::browser_mcp::BrowserMcpServer`' \
    '::BrowserControlService`' '::gate_html_preview`' '::html_preview_runner`' \
    '::is_chrome_process`' '::preview_html`' '::verify_profile_released`' \
    '::BrowserMcpConnection`' '::BrowserUiAdmission`' '::missing_browser_caller_error`' \
    '`gitterm_browser::browser_mcp::prepare`' '::prepare_production_scoped`' \
    '`gitterm_core::attention_notifications::post_notification_script`' '`gitterm_core::codex_exec`' \
    '`gitterm_core::codex_runner::run_with`' '`gitterm_core::find::watch`' \
    '`gitterm_core::gh_identity::gh_command`' '`gitterm_core::gh_identity::repository_slug_for`' '`gitterm_core::gh_identity::resolve`' \
    '`gitterm_core::git_facts::git_text`' '`gitterm_core::git_facts::run_git_records`' \
    '`gitterm_core::git_status`' '`gitterm_core::issues::fetch_round`' \
    '`gitterm_core::merge_plan::write_atomically`' '`gitterm_core::remote::token`' \
    '`gitterm_core::review::collect`' '`gitterm_core::task_mcp::prepare_on`'
reject_host_apis gitterm_compile_stage9_preview_fixtures 'error[E0599]' \
    'named `fixture_launch` found for struct `ServiceContext`' \
    'named `recheck_git_work_trees` found for struct `ServiceContext`'
reject_host_apis gitterm_compile_stage9_state_lock 'error[E0599]' \
    'named `acquire` found for struct `StateLock`' 'named `acquire_named` found for struct `StateLock`' \
    'named `acquire_named_in_existing_root` found for struct `StateLock`' \
    'named `try_acquire` found for struct `StateLock`' \
    'named `try_acquire_shared_in_existing_root` found for struct `StateLock`'
reject_host_apis gitterm_compile_stage9_atomic_writer 'could not find `atomic_file` in `gitterm_core`'
reject_host_apis gitterm_compile_stage9_layout_writer 'error[E0599]' 'named `claim_writer` found for struct' 'cannot find `WriterLease` in `preview`'
reject_host_apis gitterm_compile_stage9_store_imports 'error[E0432]' \
    '::launch_instructions' '::save_settings' '::write_launch_file' \
    '::save_to' '::create_work_folder' '::commit`' '::commit_for_shutdown'
reject_host_apis gitterm_compile_stage9_store_methods 'error[E0599]' \
    'named `open_desktop`' 'named `open`' 'named `with_lock`' 'named `pr_control`' \
    'named `save_plan_limits`' 'named `save_settings`'
scripts/cargo.sh rustc "${fixture[@]}" --features gitterm-browser/agent-host,gitterm-core/acp-host,gitterm-core/claude-native-host,gitterm-core/agent-connection-secrets -- \
    --cfg gitterm_compile_host_imports --cfg gitterm_compile_pr_host_import \
    --cfg gitterm_compile_task_constructor --cfg gitterm_compile_worker_constructor \
    --cfg gitterm_compile_writable_store --cfg gitterm_compile_acp_host_imports \
    --cfg gitterm_compile_stage8_host_imports --cfg gitterm_compile_stage9_host_imports \
    --cfg gitterm_compile_stage9_layout_writer --cfg gitterm_compile_stage9_atomic_writer --cfg gitterm_compile_stage9_state_lock \
    --cfg gitterm_compile_stage9_preview_fixtures \
    --cfg gitterm_compile_stage9_store_imports --cfg gitterm_compile_stage9_store_methods
