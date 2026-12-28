#!/bin/bash
# Run the real supervisor fixture in the current macOS login session.
set -eu

cd -- "$(dirname -- "$0")/.."
[ "$(uname -s)" = Darwin ] || { echo "The agent update fixture requires macOS launchd." >&2; exit 1; }
if [ "$#" -gt 1 ] || { [ "$#" -eq 1 ] && [ "$1" != --stage8 ] && [ "$1" != --closed-desktop ]; }; then
    echo "Usage: $0 [--stage8 | --closed-desktop]" >&2
    exit 2
fi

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
trap 'exit 130' INT
trap 'exit 143' TERM

if [ "$#" -eq 1 ]; then
    binaries=("${GITTERM_STAGE8_LEGACY_AGENT:-}" "${GITTERM_STAGE8_RELEASE_AGENT:-}")
    if [ "$1" = --closed-desktop ]; then
        binaries+=("${GITTERM_STAGE8_NEXT_AGENT:-}")
    fi
    for binary in "${binaries[@]}"; do
        case "$binary" in
            /*) [ -x "$binary" ] && continue ;;
        esac
        echo "Set absolute executable paths in GITTERM_STAGE8_LEGACY_AGENT and GITTERM_STAGE8_RELEASE_AGENT, plus GITTERM_STAGE8_NEXT_AGENT for --closed-desktop." >&2
        exit 2
    done
fi

rehearse() {
    local output status=0
    output=$(mktemp) || return 1
    RUST_TEST_THREADS=4 nice -n 10 scripts/cargo.sh test --locked -p gitterm-v6 --lib -j "${CARGO_BUILD_JOBS:-3}" \
        "$1" -- --ignored --exact --nocapture > "$output" 2>&1 || status=$?
    cat "$output"
    if [ "$status" -eq 0 ] &&
        ! awk '/^test result: ok\. 1 passed;/ {ran=1} END {exit !ran}' "$output"; then
        echo "The requested launchd rehearsal did not run: $1" >&2
        status=77
    fi
    rm -f "$output"
    return "$status"
}

if [ "${1:-}" = --stage8 ]; then
    rehearse agentd::update::guard::tests::release::successful::transition_reaches_done_and_owner_can_restore_the_old_agent
fi
if [ "${1:-}" != --closed-desktop ]; then
    rehearse agentd::update::guard::tests::scratch_launchd_recovers_without_manual_kick
fi
if [ "${1:-}" = --stage8 ]; then
    rehearse agentd::update::guard::tests::release::release_rehearsal_with_real_binaries
fi
if [ "${1:-}" = --closed-desktop ]; then
    rehearse agentd::update::guard::tests::release::successful::waiting_update_activates_after_work_ends_without_a_desktop
fi
