#!/bin/bash
# Check both complete lockfiles, including dependencies for non-host targets.
set -euo pipefail
cd "$(dirname "$0")/.."
if [ ! -r Cargo.lock ] || [ ! -r gpui/Cargo.lock ]; then
    echo "Both Cargo.lock and gpui/Cargo.lock are required" >&2
    exit 1
fi
if grep -Eq '^name = "iced([_-][^"]*)?"$' gpui/Cargo.lock; then
    echo "Iced dependency leaked into gitterm-gpui" >&2
    exit 1
fi
if grep -Eq '^name = "(gpui([_-][^"]*)?|lb-wry)"$' Cargo.lock; then
    echo "GPUI dependency leaked into gitterm-v6" >&2
    exit 1
fi
resolved=$(scripts/cargo.sh tree --manifest-path gpui/Cargo.toml --locked --target aarch64-apple-darwin -e normal,build --format '{p} {f}' --prefix none)
if grep -Eq '^gitterm-core .*\blegacy-iced-host\b' <<< "$resolved"; then
    echo "Legacy Iced host feature leaked into gitterm-gpui" >&2
    exit 1
fi
if grep -Eq '^gitterm-terminal .*\btest-local-pty\b' <<< "$resolved"; then
    echo "Local PTY fixture feature leaked into gitterm-gpui" >&2
    exit 1
fi
gpui_tree=$(awk '{print $1, $2}' <<< "$resolved" | sort -u)
test "$(echo "$gpui_tree" | grep '^gpui-pre v')" = 'gpui-pre v0.3.14'
test "$(echo "$gpui_tree" | grep '^gpui-kit v')" = 'gpui-kit v0.11.0'
gpui_features=$(scripts/cargo.sh tree --manifest-path gpui/Cargo.toml --locked --target aarch64-apple-darwin -e features)
if grep -Fq 'gitterm-core feature "acp-host"' <<< "$gpui_features"; then
    echo "ACP process hosting leaked into gitterm-gpui" >&2
    exit 1
fi
echo "Dependency boundary passed; one gpui-pre 0.3.14 and one gpui-kit 0.11.0"
