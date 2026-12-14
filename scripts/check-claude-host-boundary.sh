#!/bin/bash
# The released GPUI dependency graph cannot spawn or probe Claude locally.
set -euo pipefail
cd "$(dirname "$0")/.."
fixture=$(mktemp -d "${TMPDIR:-/tmp}/gitterm-claude-boundary.XXXXXXXX")
trap 'rm -rf "$fixture"' EXIT
mkdir "$fixture/src"
scripts/cargo.sh tree --manifest-path gpui/Cargo.toml --locked --all-features \
    -p gitterm-gpui --edges features,no-dev > "$fixture/features.log"
if grep -Fq 'gitterm-core feature "claude-native-host"' "$fixture/features.log"; then
    echo "The GPUI release enables the native Claude host feature" >&2
    exit 1
fi
python3 - "$PWD" "$fixture" <<'PYTHON'
import json
import pathlib
import sys

repo, fixture = map(pathlib.Path, sys.argv[1:])
(fixture / "Cargo.toml").write_text(
    "[package]\nname = \"claude-client-boundary\"\nversion = \"0.0.0\"\nedition = \"2024\"\n"
    "[dependencies]\n"
    f"gitterm-gpui-shell = {{ path = {json.dumps(str(repo / 'gpui/crates/shell'))} }}\n"
    f"gitterm-core = {{ path = {json.dumps(str(repo / 'crates/gitterm-core'))}, features = [\"runtime\"] }}\n"
)
PYTHON
cp gpui/Cargo.lock "$fixture/Cargo.lock"
printf '%s\n' 'use gitterm_gpui_shell as _;' 'fn main() { let _ = gitterm_core::chat::runtime::Session::from_port; }' > "$fixture/src/main.rs"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/gpui/target}"
scripts/cargo.sh check --manifest-path "$fixture/Cargo.toml" --quiet
cp tests/fixtures/claude-client-no-native-host.rs "$fixture/src/main.rs"
if scripts/cargo.sh check --manifest-path "$fixture/Cargo.toml" --quiet > "$fixture/errors.log" 2>&1; then
    echo "GPUI can compile native Claude host calls" >&2
    exit 1
fi
for name in spawn spawn_runtime; do
    grep -Fq "named \`$name\` found for struct" "$fixture/errors.log" || {
        cat "$fixture/errors.log" >&2
        exit 1
    }
done
for name in run_session_program resolve_claude_program local_launch; do
    grep -Fq "cannot find value \`$name\`" "$fixture/errors.log" || {
        cat "$fixture/errors.log" >&2
        exit 1
    }
done
echo "GPUI Claude host boundary passed"
