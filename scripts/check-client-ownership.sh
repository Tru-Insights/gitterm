#!/bin/bash
# Check the shipped client from a release bundle. Individual checks can also
# be invoked by name, including by a gate that schedules them independently.
set -euo pipefail
cd "$(dirname "$0")/.."
repo=$PWD
guard=$repo/gpui/ownership-guard
work=$(mktemp -d "${TMPDIR:-/tmp}/gitterm-client-ownership.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
# The checks below read Cargo's output. CI asks Cargo for colour.
export CARGO_TERM_COLOR=never
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-5}
[[ "$CARGO_BUILD_JOBS" =~ ^[1-5]$ ]] || { echo 'CARGO_BUILD_JOBS must be 1–5' >&2; exit 1; }

tree() {
    scripts/cargo.sh tree --edges normal,build --prefix depth -f '{p}|{f}' "$@"
}

g1() {
    local work=$work/g1
    mkdir "$work" || return 1
    local status=0 name code
    tree --manifest-path gpui/Cargo.toml --workspace --locked --features stt > "$work/desktop" ||
        { echo 'G1 error: cargo tree failed for GPUI' >&2; return 1; }
    python3 "$guard/dependency_edges.py" gitterm-gpui "$work/desktop" || status=$?
    tree --manifest-path Cargo.toml -p gitterm-mobile --target aarch64-apple-ios --locked > "$work/mobile" ||
        { echo 'G1 error: cargo tree failed for mobile' >&2; return 1; }
    python3 "$guard/dependency_edges.py" gitterm-mobile "$work/mobile" || status=$?

    mkdir "$work/src"
    printf 'fn main() {}\n' > "$work/src/main.rs"
    cp gpui/Cargo.lock "$work/Cargo.lock"
    cat > "$work/pty.tree" <<'TREE'
0ownership-negative v0.0.0|
1gitterm-terminal v0.0.0|test-local-pty
TREE
    code=0
    python3 "$guard/dependency_edges.py" ownership-negative "$work/pty.tree" > "$work/pty.log" 2>&1 || code=$?
    [[ "$code" == 2 ]] && grep -Fq 'gitterm-terminal enables test-local-pty' "$work/pty.log" || return 1
    for name in core-host browser-host inference notify; do
        python3 - "$repo" "$work" "$name" <<'PY'
import json
from pathlib import Path
import shutil
import sys

repo, fixture = map(Path, sys.argv[1:3])
control = sys.argv[3]
core = repo / "crates/gitterm-core"
browser = repo / "crates/gitterm-browser"
if control == "notify":
    copy = fixture / "gitterm-core"
    shutil.copytree(core, copy, ignore=shutil.ignore_patterns("target"))
    manifest = copy / "Cargo.toml"
    manifest.write_text(manifest.read_text().replace('runtime = [', 'runtime = ["dep:notify", ', 1))
    core = copy
feature = {"core-host": "agent-host", "inference": "stt-inference"}.get(control, "runtime")
if control == "browser-host":
    dependency = f'gitterm-browser = {{ path = {json.dumps(str(browser))}, features = ["agent-host"] }}'
else:
    dependency = f'gitterm-core = {{ path = {json.dumps(str(core))}, features = ["{feature}"] }}'
(fixture / "Cargo.toml").write_text(
    '[package]\nname = "ownership-negative"\nversion = "0.0.0"\nedition = "2021"\n'
    f'[dependencies]\n{dependency}\n'
)
PY
        # The copied lock pins versions; a clean machine may still need to fetch them.
        tree --manifest-path "$work/Cargo.toml" > "$work/$name.tree" || return 1
        code=0
        python3 "$guard/dependency_edges.py" ownership-negative "$work/$name.tree" > "$work/$name.log" 2>&1 || code=$?
        [[ "$code" == 2 ]] || { cat "$work/$name.log" >&2; return 1; }
        case "$name" in
            core-host) grep -Fq 'gitterm-core enables agent-host' "$work/$name.log" || return 1 ;;
            browser-host) grep -Fq 'gitterm-browser enables agent-host' "$work/$name.log" || return 1 ;;
            inference) grep -Fq 'gitterm-core enables stt-inference' "$work/$name.log" || return 1 ;;
            notify) grep -Fq 'gitterm-core -> notify' "$work/$name.log" || return 1 ;;
        esac
    done
    if tree --manifest-path "$work/missing/Cargo.toml" > "$work/missing.log" 2>&1; then
        echo 'G1 missing-manifest control succeeded' >&2
        return 1
    fi
    grep -Fq 'does not exist' "$work/missing.log" || return 1
    echo 'G1 controls passed'
    return "$status"
}

g2() {
    local work=$work/g2
    mkdir "$work" || return 1
    local status=0 method
    export CLIPPY_CONF_DIR=$guard
    scripts/cargo.sh clippy --manifest-path gpui/Cargo.toml --workspace --locked --features stt -- \
        -D warnings -D clippy::disallowed_methods -D clippy::disallowed_types > "$work/desktop-clippy.log" 2>&1 || status=$?
    cat "$work/desktop-clippy.log"
    if grep -Fq 'does not refer to a reachable' "$work/desktop-clippy.log"; then
        echo 'G2 error: a required Clippy path did not resolve' >&2
        status=1
    fi
    if [[ "$status" == 0 ]] && ! grep -Fq 'Finished `dev` profile' "$work/desktop-clippy.log"; then
        echo 'G2 error: Clippy did not report a completed production check' >&2
        status=1
    fi

    mkdir "$work/src"
    cp tests/fixtures/ownership-guard-negative/main.rs "$work/src/main.rs"
    cp gpui/Cargo.lock "$work/Cargo.lock"
    python3 - "$repo" "$work/Cargo.toml" <<'PY'
import json
from pathlib import Path
import sys

repo = Path(sys.argv[1])
core = json.dumps(str(repo / "crates/gitterm-core"))
Path(sys.argv[2]).write_text(
    '[package]\nname = "ownership-negative"\nversion = "0.0.0"\nedition = "2021"\n'
    '[dependencies]\n'
    f'gitterm-core = {{ path = {core}, features = ["stt-inference"] }}\n'
    'tokio = { version = "1", features = ["fs"] }\n'
    'async-process = "2"\nasync-fs = "2"\nopen = "5"\ntempfile = "3"\nlibc = "0.2"\n'
)
PY
    if CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/gpui/target}" scripts/cargo.sh clippy \
        --manifest-path "$work/Cargo.toml" -- \
        -D clippy::disallowed_methods -D clippy::disallowed_types > "$work/clippy.log" 2>&1; then
        echo 'G2 fixture compiled without a denied call' >&2
        return 1
    fi
    for method in 'std::process::Command::new' 'tokio::fs::write' \
        'tempfile::NamedTempFile::persist' 'std::net::UdpSocket::bind' \
        'gitterm_core::dictation::Transcriber::load' 'async_process::Command::new' \
        'async_fs::write' 'open::that' 'std::fs::DirBuilder::create' \
        'libc::kqueue' 'libc::kevent'; do
        grep -F "use of a disallowed method" "$work/clippy.log" | grep -Fq "$method" || {
            cat "$work/clippy.log" >&2
            echo "G2 fixture did not diagnose $method" >&2
            return 1
        }
    done
    echo 'G2 Clippy controls passed'
    return "$status"
}

g4() {
    local work=$work/g4
    mkdir "$work" || return 1
    local bundle=$1 status=0 control
    local binary="$bundle/Contents/MacOS/gitterm-gpui"
    python3 "$guard/imports.py" "$binary" "$guard/imports.txt" || status=$?
    scripts/verify-gpui-bundle.sh --agent-owned-stt "$bundle" || status=1
    cat > "$work/watch.c" <<'C'
#include <CoreServices/CoreServices.h>
static void on_events(ConstFSEventStreamRef stream, void *info, size_t count,
    void *paths, const FSEventStreamEventFlags flags[], const FSEventStreamEventId ids[]) {}
int main(void) {
    const void *root = CFSTR("/");
    CFArrayRef paths = CFArrayCreate(NULL, &root, 1, &kCFTypeArrayCallBacks);
    FSEventStreamCallback callback = &on_events;
    FSEventStreamRef stream = FSEventStreamCreate(NULL, callback, NULL, paths,
        kFSEventStreamEventIdSinceNow, 1.0, 0);
    CFRelease(paths);
    if (stream != NULL) FSEventStreamRelease(stream);
    return stream == NULL;
}
C
    cat > "$work/listen.c" <<'C'
#include <stddef.h>
#include <sys/socket.h>
int main(void) {
    return listen(0, 1) + accept(0, NULL, NULL);
}
C
    clang -framework CoreServices "$work/watch.c" -o "$work/watch" || return 1
    clang "$work/listen.c" -o "$work/listen" || return 1
    for control in watch listen; do
        if python3 "$guard/imports.py" "$work/$control" "$guard/imports.txt" > "$work/$control.log" 2>&1; then
            echo "G4 $control fixture passed" >&2
            return 1
        fi
    done
    grep -Fq 'G4 violation: unexpected import FSEventStreamCreate' "$work/watch.log" || return 1
    grep -Fq 'G4 violation: unexpected import listen' "$work/listen.log" || return 1
    grep -Fq 'G4 violation: unexpected import accept' "$work/listen.log" || return 1
    # The bundled agent gives the control genuine Whisper symbols from the
    # same build. The changed bundle is re-signed so signing cannot mask it.
    ditto "$bundle" "$work/whisper.app" || return 1
    cp "$work/whisper.app/Contents/MacOS/gitterm-v6-agent" \
        "$work/whisper.app/Contents/MacOS/gitterm-gpui" || return 1
    codesign --force --deep -s - "$work/whisper.app" || return 1
    if scripts/verify-gpui-bundle.sh --agent-owned-stt "$work/whisper.app" > "$work/whisper.log" 2>&1; then
        echo 'G4 Whisper bundle control passed' >&2
        return 1
    fi
    grep -Fq 'Desktop contains Whisper inference symbols' "$work/whisper.log" || {
        cat "$work/whisper.log" >&2
        return 1
    }
    echo 'G4 import and bundle controls passed'
    return "$status"
}

scan() {
    scripts/cargo.sh test --locked --test gpui_agent_only_guard
}

case "${1:-}" in
    g1) [[ $# == 1 ]]; g1 ;;
    g2) [[ $# == 1 ]]; g2 ;;
    g4) [[ $# == 2 ]]; g4 "$2" ;;
    scan) [[ $# == 1 ]]; scan ;;
    all)
        [[ $# == 2 ]]
        g1 & graph_pid=$!
        g4 "$2" & imports_pid=$!
        # These Cargo checks use different target directories.
        if [[ "$CARGO_BUILD_JOBS" == 1 ]]; then
            (status=0; g2 || status=1; scan || status=1; exit "$status") & source_pid=$!
            pids=("$graph_pid" "$imports_pid" "$source_pid")
        else
            CARGO_BUILD_JOBS=$((CARGO_BUILD_JOBS / 2)) g2 & lint_pid=$!
            CARGO_BUILD_JOBS=$((CARGO_BUILD_JOBS - CARGO_BUILD_JOBS / 2)) scan & source_pid=$!
            pids=("$graph_pid" "$imports_pid" "$lint_pid" "$source_pid")
        fi
        status=0
        for pid in "${pids[@]}"; do
            wait "$pid" || status=1
        done
        exit "$status"
        ;;
    *) echo "Usage: $0 g1|g2|scan|{g4|all <release.app>}" >&2; exit 1 ;;
esac
