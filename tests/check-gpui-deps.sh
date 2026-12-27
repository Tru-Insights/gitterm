#!/bin/bash
# Regression coverage: lockfile boundaries must also catch non-host packages.
set -euo pipefail
PROJECT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
FIXTURE=$(mktemp -d "${TMPDIR:-/tmp}/gitterm-gpui-deps.XXXXXXXX")
trap 'rm -rf "$FIXTURE"' EXIT
mkdir -p "$FIXTURE/scripts" "$FIXTURE/gpui"
cp "$PROJECT_DIR"/scripts/check-{gpui-deps,claude-host-boundary}.sh "$FIXTURE/scripts/"
cat > "$FIXTURE/scripts/cargo.sh" <<'CARGO'
#!/bin/sh
case " $* " in *" --all-features "*) ;; *) exit 1 ;; esac
case " $* " in *" -p gitterm-gpui "*) ;; *) exit 1 ;; esac
case "$*" in
    *features,no-dev*) cat gpui-features.txt ;;
    *) cat gpui-tree.txt ;;
esac
CARGO
chmod +x "$FIXTURE/scripts/cargo.sh"
cd "$FIXTURE"
: > gpui-features.txt
printf 'gpui-pre v0.3.14\ngpui-kit v0.11.0\n' > gpui-tree.txt
printf 'name = "gitterm-v6"\n' > Cargo.lock
printf 'name = "gitterm-gpui"\n' > gpui/Cargo.lock
scripts/check-gpui-deps.sh

printf 'gitterm-terminal v0.0.0 test-local-pty\n' >> gpui-tree.txt
if scripts/check-gpui-deps.sh > result.log 2>&1; then
    echo "Boundary accepted the local PTY fixture feature in GPUI" >&2
    exit 1
fi
grep -q 'Local PTY fixture feature leaked into gitterm-gpui' result.log
printf 'gpui-pre v0.3.14\ngpui-kit v0.11.0\n' > gpui-tree.txt

printf 'gitterm-core feature "acp-host"\n' > gpui-features.txt
if scripts/check-gpui-deps.sh > result.log 2>&1; then
    echo "Boundary accepted the ACP host feature in GPUI" >&2
    exit 1
fi
grep -q 'ACP process hosting leaked' result.log

printf 'gitterm-core feature "claude-native-host"\n' > gpui-features.txt
if scripts/check-claude-host-boundary.sh > result.log 2>&1; then
    echo "Boundary accepted the Claude host feature in GPUI" >&2
    exit 1
fi
grep -q 'GPUI release enables the native Claude host feature' result.log
: > gpui-features.txt

printf 'name = "iced_core"\n' >> gpui/Cargo.lock
if scripts/check-gpui-deps.sh > result.log 2>&1; then
    echo "Boundary accepted Iced in the GPUI lockfile" >&2
    exit 1
fi
grep -q 'Iced dependency leaked' result.log
printf 'name = "gitterm-gpui"\n' > gpui/Cargo.lock
printf 'name = "gpui-pre"\n' >> Cargo.lock
if scripts/check-gpui-deps.sh > result.log 2>&1; then
    echo "Boundary accepted GPUI in the Iced lockfile" >&2
    exit 1
fi
grep -q 'GPUI dependency leaked' result.log
printf 'name = "gitterm-v6"\n' > Cargo.lock
printf 'gpui-pre v0.3.11\n' >> gpui-tree.txt
if scripts/check-gpui-deps.sh > result.log 2>&1; then
    echo "Boundary accepted multiple gpui-pre versions" >&2
    exit 1
fi
rm Cargo.lock
if scripts/check-gpui-deps.sh > result.log 2>&1; then
    echo "Boundary accepted a missing root lockfile" >&2
    exit 1
fi
grep -q 'Both Cargo.lock and gpui/Cargo.lock are required' result.log
echo "Dependency boundary regression checks passed"
