#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."

fixture=(--manifest-path gpui/Cargo.toml --locked -p gitterm-gpui --example terminal_host_boundary)
log=$(mktemp)
trap 'rm -f "$log"' EXIT
scripts/cargo.sh check "${fixture[@]}"
if scripts/cargo.sh rustc "${fixture[@]}" -- --cfg gitterm_compile_local_pty >"$log" 2>&1; then
    echo "Production GPUI can compile the local PTY fixture API" >&2
    exit 1
fi
for diagnostic in \
    'named `new` found for struct `Backend`' \
    'named `new_deferred` found for struct `Backend`' \
    'named `start` found for struct `TerminalLaunch`' \
    'named `launch` found for struct `TerminalView`' \
    'named `new_deferred` found for struct `TerminalView`'; do
    if ! grep -Fq "$diagnostic" "$log"; then
        cat "$log" >&2
        exit 1
    fi
done
scripts/cargo.sh rustc "${fixture[@]}" --features gitterm-terminal/test-local-pty -- \
    --cfg gitterm_compile_local_pty
