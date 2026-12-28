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
    'error[E0599]' 'named `new` found for struct `LivePrs`'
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
scripts/cargo.sh rustc "${fixture[@]}" --features gitterm-browser/agent-host,gitterm-core/acp-host,gitterm-core/claude-native-host -- \
    --cfg gitterm_compile_host_imports --cfg gitterm_compile_pr_host_import \
    --cfg gitterm_compile_task_constructor --cfg gitterm_compile_worker_constructor \
    --cfg gitterm_compile_writable_store --cfg gitterm_compile_acp_host_imports \
    --cfg gitterm_compile_stage8_host_imports
