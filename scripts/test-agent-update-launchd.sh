#!/bin/bash
# Run the real supervisor fixture in the current macOS login session.
set -eu

cd -- "$(dirname -- "$0")/.."
[ "$(uname -s)" = Darwin ] || { echo "The agent update fixture requires macOS launchd." >&2; exit 1; }

GITTERM_SLICE4_SCRATCH_PREFIX="org.example.gitterm-slice4.$(/usr/bin/uuidgen)."
export GITTERM_SLICE4_SCRATCH_PREFIX

scratch_jobs() {
    local jobs
    jobs=$(/bin/launchctl list) || return
    printf '%s\n' "$jobs" | awk -v prefix="$GITTERM_SLICE4_SCRATCH_PREFIX" 'index($3, prefix) == 1 { print $3 }'
}

cleanup() {
    local status=$? jobs label cleanup_failed=0
    trap - EXIT
    if jobs=$(scratch_jobs); then
        if [ -n "$jobs" ]; then
            echo "The launchd fixture left scratch jobs loaded. Removing them." >&2
            cleanup_failed=1
            while IFS= read -r label; do
                /bin/launchctl bootout "gui/$(id -u)/$label" || :
            done <<< "$jobs"
        fi
    else
        cleanup_failed=1
    fi
    if ! jobs=$(scratch_jobs) || [ -n "$jobs" ]; then
        echo "Could not verify removal of the launchd fixture's scratch jobs." >&2
        cleanup_failed=1
    fi
    [ "$status" -ne 0 ] || status=$cleanup_failed
    exit "$status"
}
trap cleanup EXIT

RUST_TEST_THREADS=4 nice -n 10 scripts/cargo.sh test --lib -j 3 \
    agentd::update::guard::tests::scratch_launchd_recovers_without_manual_kick -- \
    --ignored --exact --nocapture
