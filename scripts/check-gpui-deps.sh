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
# The workspace also selects the terminal fixture crate as a root. Apply
# --all-features to the shipped app, so it cannot select fixture-only features.
release=(--manifest-path gpui/Cargo.toml --locked --all-features -p gitterm-gpui --target aarch64-apple-darwin)
resolved=$(scripts/cargo.sh tree "${release[@]}" -e normal,build --format '{p} {f}' --prefix none)
if grep -Eq '^gitterm-terminal .*\btest-local-pty\b' <<< "$resolved"; then
    echo "Local PTY fixture feature leaked into gitterm-gpui" >&2
    exit 1
fi
gpui_tree=$(awk '{print $1, $2}' <<< "$resolved" | sort -u)
test "$(echo "$gpui_tree" | grep '^gpui-pre v')" = 'gpui-pre v0.3.14'
test "$(echo "$gpui_tree" | grep '^gpui-kit v')" = 'gpui-kit v0.11.0'
# The in-process Find fixture uses the agent crate as a dev dependency.
# Process hosting must remain absent from the desktop's build graph.
gpui_features=$(scripts/cargo.sh tree "${release[@]}" -e features,no-dev)
if grep -Fq 'gitterm-core feature "acp-host"' <<< "$gpui_features"; then
    echo "ACP process hosting leaked into gitterm-gpui" >&2
    exit 1
fi
echo "Dependency boundary passed; one gpui-pre 0.3.14 and one gpui-kit 0.11.0"
