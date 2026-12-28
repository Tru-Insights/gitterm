#!/bin/bash
# Run the Stage 8 release gates against disposable roots.
set -uo pipefail

cd -- "$(dirname -- "$0")/.."
if [ "$#" -gt 1 ]; then
    echo "Usage: $0 [absolute path to the pre-Stage 8 agent fixture]" >&2
    exit 2
fi

logs=$(mktemp -d "${TMPDIR:-/tmp}/gitterm-stage8-release.XXXXXX") || exit 1
logs=$(cd "$logs" && pwd -P) || exit 1
echo "Stage 8 logs at $logs"
export GITTERM_STAGE8_LEGACY_AGENT="${1:-${GITTERM_STAGE8_LEGACY_AGENT:-}}"
target="${CARGO_TARGET_DIR:-target}"
case "$target" in
    /*) ;;
    *) target="$PWD/$target" ;;
esac
agent_build="$target/debug/gitterm-v6-agent"
export GITTERM_STAGE8_RELEASE_AGENT="$logs/root-build/agent-current"
export GITTERM_V6_FIXTURE_AGENT="$GITTERM_STAGE8_RELEASE_AGENT"
export GITTERM_STAGE8_NEXT_AGENT="$logs/root-build/agent-next"
unset GITTERM_V6_TASK_MCP_TOKEN GITTERM_V6_TASK_MCP_URL
unset GITTERM_V6_BROWSER_MCP_TOKEN GITTERM_V6_BROWSER_MCP_URL

failed=0
current_agent_ready=0

root_cargo() {
    nice -n 10 scripts/cargo.sh "$@"
}

build_release_agents() {
    local version epoch
    version=$(awk '/^version = / {gsub(/"/, "", $3); print $3; exit}' Cargo.toml)
    epoch=$(date +%s) || return $?
    GITTERM_V6_AGENT_BUILD_VERSION="$version+$((epoch + 1)).stage8-rehearsal" root_cargo build --locked --bin gitterm-v6-agent || return $?
    cp "$agent_build" "$GITTERM_STAGE8_NEXT_AGENT" || return $?
    GITTERM_V6_AGENT_BUILD_VERSION="$version+$epoch.stage8-rehearsal" root_cargo build --locked --bin gitterm-v6-agent || return $?
    cp "$agent_build" "$GITTERM_STAGE8_RELEASE_AGENT"
}

gpui_cargo() {
    local command=$1
    shift
    root_cargo "$command" --manifest-path gpui/Cargo.toml "$@"
}

check() {
    local name=$1 status=0 outcome
    shift
    (
        export CHECK_ROOT="$logs/$name"
        mkdir -p "$CHECK_ROOT" || exit 1
        export GITTERM_V6_CONFIG_DIR="$CHECK_ROOT/desktop"
        export GITTERM_V6_AGENT_CONFIG_DIR="$CHECK_ROOT/agent"
        export GITTERM_GPUI_CONFIG_DIR="$CHECK_ROOT/gpui"
        "$@"
    ) > "$logs/$name.log" 2>&1 || status=$?
    case "$status" in
        0) outcome=PASS ;;
        77) outcome=SKIP ;;
        *) outcome=FAIL ;;
    esac
    printf '%s %s (exit %d) %s\n' "$name" "$outcome" "$status" "$logs/$name.log"
    if [ "$status" -ne 0 ] && [ "$status" -ne 77 ]; then
        awk -v gate="$name" '
            /^test .* \.\.\. FAILED$/ { print gate " failed test " $2 }
            /^Expected [0-9]+ tests to pass/ { print gate ": " $0 }
        ' "$logs/$name.log"
    fi
    return "$status"
}

gate() {
    check "$@" || failed=1
}

join_checks() {
    local pid
    for pid in "$@"; do wait "$pid" || failed=1; done
}

current_agent() {
    if [ "$current_agent_ready" -ne 1 ]; then
        echo "The release agent build failed."
        return 77
    fi
    "$@"
}

legacy_agent() {
    case "$GITTERM_STAGE8_LEGACY_AGENT" in
        /*) if [ -x "$GITTERM_STAGE8_LEGACY_AGENT" ]; then "$@"; return $?; fi ;;
    esac
    echo "Supply an absolute path to an executable pre-Stage 8 agent fixture."
    return 77
}

test_output() {
    local expected=$1 status=0 passed
    shift
    "$@" > "$CHECK_ROOT/test.log" 2>&1 || status=$?
    cat "$CHECK_ROOT/test.log"
    [ "$status" -eq 0 ] || return "$status"
    passed=$(awk '/^test result: ok\. [0-9]+ passed;/ {total += $4} END {print total + 0}' "$CHECK_ROOT/test.log")
    if [ "$passed" -ne "$expected" ]; then
        echo "Expected $expected tests to pass, got $passed."
        return 1
    fi
}

shell_test() {
    local expected=$1
    shift
    test_output "$expected" gpui_cargo test --locked -p gitterm-gpui-shell --lib "$@"
}

outage_matrix() (
    export GITTERM_STAGE8_OUTAGE_ID="$(/usr/bin/uuidgen | tr '[:upper:]' '[:lower:]')"
    [ -n "$GITTERM_STAGE8_OUTAGE_ID" ] || exit 1
    local scratch="gui/$(id -u)/org.example.gitterm-stage8-outage.$GITTERM_STAGE8_OUTAGE_ID"
    cleanup() {
        local status=$?
        trap - EXIT
        if /bin/launchctl print "$scratch" >/dev/null 2>&1; then
            /bin/launchctl bootout "$scratch" || status=1
        fi
        if /bin/launchctl print "$scratch" >/dev/null 2>&1; then
            echo "Scratch outage job is still loaded."
            status=1
        fi
        exit "$status"
    }
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    shell_test 1 local_agent::lifecycle::connection::tests::outage::unavailable_installation_states_recover_without_a_click \
        -- --ignored --exact --nocapture
)

legacy_desktop() {
    GITTERM_V6_FIXTURE_AGENT="$GITTERM_STAGE8_LEGACY_AGENT" shell_test 1 \
        content::client::tests::legacy_agent_serves_remote_content_and_plain_shells \
        -- --ignored --exact --nocapture
}

compare_health_timing() {
    awk '
        function ns(value) {
            if (value ~ /ns$/) return value + 0
            if (value ~ /µs$/) return (value + 0) * 1000
            if (value ~ /ms$/) return (value + 0) * 1000000
            if (value ~ /s$/) return (value + 0) * 1000000000
            return -1
        }
        /median full draw: health=/ {
            sub(/^.*median full draw: health=/, "")
            split($0, value, ", ")
            sub(/^pulse=/, "", value[2])
            sub(/^Shell only=/, "", value[3])
            health = ns(value[1]); pulse = ns(value[2]); shell = ns(value[3])
            measured = health > 0 && pulse > 0 && shell > 0
        }
        END {
            if (!measured) exit 77
            exit !(health <= pulse * (release ? 1.02 : 1) &&
                (release == 0 || health <= shell + 1000000))
        }
    ' release="$1" "$2"
}

health_timing() {
    shell_test 1 "$@" idle_redraw_tests::health_event_draw_time_at_scale -- --ignored --exact --nocapture || return $?
    compare_health_timing "$#" "$CHECK_ROOT/test.log"
}

health_timing_self_check() {
    printf '%s\n' 'median full draw: health=102ms, pulse=100ms, Shell only=102ms' |
        compare_health_timing 1 /dev/stdin || return $?
    local result=0
    printf '%s\n' 'median full draw: health=105ms, pulse=100ms, Shell only=105ms' |
        compare_health_timing 1 /dev/stdin || result=$?
    [ "$result" -eq 1 ]
}

export CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=3
check root-build build_release_agents &
root_pid=$!
check desktop-build gpui_cargo build --locked &
desktop_pid=$!
if wait "$root_pid"; then
    current_agent_ready=1
else
    failed=1
fi
join_checks "$desktop_pid"

check p1-no-agent current_agent shell_test 2 -- client_starts_and_quits_without_an_agent client_process_and_file_audit &
first=$!
check p4-standalone-agent test_output 1 root_cargo test --locked -p gitterm-v6 --test terminal_agent_ownership &
second=$!
join_checks "$first" "$second"

check p2-lifecycle legacy_agent outage_matrix &
first=$!
check p5-content-shape-admission test_output 3 root_cargo test --locked -p gitterm-v6 --lib -- \
    legacy_read_shapes_refused_for_every_caller picker_listdir_still_served stage4_proto_additive &
second=$!
join_checks "$first" "$second"

check p2-retained-content current_agent shell_test 3 -- viewer_reads_through_agent \
    repo_agent_down_keeps_stale_data_and_recovers watch_hosts_recovers_after_the_owner_agent_restarts &
first=$!
check p4-agent-services test_output 3 root_cargo test --locked -p gitterm-v6 --lib -- \
    terminal_log_placement_flows_through_launch_and_attach turn_snapshots_maintained_without_clients artifact_written_by_agent_and_swept &
second=$!
join_checks "$first" "$second"

gate p3-update-rehearsal current_agent legacy_agent scripts/test-agent-update-launchd.sh --stage8

check p5-real-legacy-agent legacy_agent legacy_desktop &
first=$!
check p4-when-idle-dispatch current_agent legacy_agent scripts/test-agent-update-launchd.sh --closed-desktop &
second=$!
join_checks "$first" "$second"

gate p5-desktop-compatibility shell_test 3 -- legacy_shape_sent_only_to_remote_without_content_v1 \
    preview_without_agent_spawns_nothing preview_with_pre_stage8_agent_spawns_nothing preview_starts_supervised_tasks_at_launch
gate p5-terminal-fallback test_output 1 root_cargo test --locked --workspace --lib \
    older_agent_opens_plain_shell_and_refuses_to_drop_startup_command
gate p4-idle-admission test_output 3 root_cargo test --locked -p gitterm-v6 --lib -- \
    update_waits_for_idle idle_update_counts_terminals idle_update_waits_for_task_operations_to_commit

check root-format root_cargo fmt --all -- --check &
first=$!
check desktop-format gpui_cargo fmt --all -- --check &
second=$!
join_checks "$first" "$second"

check root-lint root_cargo clippy --workspace --locked --all-targets -- -D warnings &
first=$!
check desktop-lint gpui_cargo clippy --workspace --locked --all-targets -- -D warnings &
second=$!
join_checks "$first" "$second"

check desktop-host-boundary nice -n 10 scripts/check-agent-only-host-apis.sh &
first=$!
check desktop-dependencies nice -n 10 tests/check-gpui-deps.sh &
second=$!
join_checks "$first" "$second"

# Measure the idle CPU budget once, with the other checks stopped.
check root-tests root_cargo test --workspace --locked --no-fail-fast -- --skip agent_idle_cpu_budget &
first=$!
check desktop-tests current_agent gpui_cargo test --workspace --locked --no-fail-fast &
second=$!
join_checks "$first" "$second"

export CARGO_BUILD_JOBS=5 RUST_TEST_THREADS=1
gate budget-71-panes current_agent shell_test 1 idle_redraw_tests::big_workspace_attention_pulse_budget -- --exact --nocapture
gate budget-health-redraw current_agent shell_test 1 idle_redraw_tests::health_event_renders_only_status_views -- --exact --nocapture
gate budget-health-time-self-check health_timing_self_check
gate budget-health-time-debug current_agent health_timing
gate budget-health-time-release current_agent health_timing --release
gate budget-idle-client-health shell_test 1 idle_lifecycle_does_no_work_and_handshakes_once_with_a_replacement
gate budget-idle-agent-health test_output 1 root_cargo test --locked -p gitterm-v6 --lib idle_health_never_enumerates
gate budget-idle-terminal-logs test_output 1 root_cargo test --locked -p gitterm-v6 --lib terminal_logs_idle_zero
gate budget-idle-agent-cpu test_output 1 root_cargo test --locked -p gitterm-v6 --lib agent_idle_cpu_budget -- --nocapture

exit "$failed"
