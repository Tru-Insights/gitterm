#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."

check_allocators() {
    local matches
    matches=$(find "$@" -name '*.rs' -exec grep -nHE \
        'tty[[:space:]]*::[[:space:]]*new([^[:alnum:]_]|$)|openpty|portable[_-]pty' {} + || :)
    # The backend's two fixture constructors and the fixture-only PTY module
    # are checked by the compile controls below.
    matches=$(printf '%s\n' "$matches" | grep -vE \
        '^gpui/crates/terminal/src/(pty\.rs:[0-9]+:|backend\.rs:[0-9]+:[[:space:]]*let pty = tty::new\(&pty_config, size\.into\(\), 278\)\?;)' || :)
    if [[ -n "$matches" ]]; then
        printf 'Unexpected GPUI terminal allocator:\n%s\n' "$matches" >&2
        return 1
    fi
}

negative=$(mktemp -d)
fixture=(--manifest-path gpui/Cargo.toml --locked -p gitterm-gpui --example terminal_host_boundary)
log=$(mktemp)
trap 'rm -rf "$negative"; rm -f "$log"' EXIT
check_allocators gpui/src gpui/crates
for allocator in 'tty::new' 'openpty' 'portable_pty::native_pty_system'; do
    printf 'fn forbidden() { %s(); }\n' "$allocator" > "$negative/production.rs"
    if check_allocators "$negative" >"$log" 2>&1; then
        echo "Allocator guard missed $allocator" >&2
        exit 1
    fi
done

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
