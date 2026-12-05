#!/bin/bash
# Build the native phone bridge and its matching generated Swift interface.
set -euo pipefail
if [ "$#" -ne 1 ] || [ -z "$1" ]; then
    echo "Usage: $0 OUTPUT_DIRECTORY" >&2
    exit 2
fi
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
export DEVELOPER_DIR=${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}
export IPHONEOS_DEPLOYMENT_TARGET=${IPHONEOS_DEPLOYMENT_TARGET:-17.0}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target/mobile}
case "$CARGO_TARGET_DIR" in
    "$ROOT"/*) ;;
    *) echo "CARGO_TARGET_DIR must be inside this worktree" >&2; exit 2 ;;
esac
mkdir -p "$1" "$CARGO_TARGET_DIR"
OUTPUT=$(cd "$1" && pwd)
STAGING=$(mktemp -d "$CARGO_TARGET_DIR/xcframework.XXXXXX")
trap 'rm -rf "$STAGING"' EXIT
for TARGET in aarch64-apple-ios aarch64-apple-ios-sim; do
    nice -n 10 scripts/cargo.sh build -p gitterm-mobile --lib --release --target "$TARGET" -j 4
done
nice -n 10 scripts/cargo.sh run -p gitterm-mobile --features bindgen --bin uniffi-bindgen --release -j 4 -- \
    generate "$CARGO_TARGET_DIR/aarch64-apple-ios/release/libgitterm_mobile.a" \
    --language swift --out-dir "$STAGING/bindings"
mkdir -p "$STAGING/headers"
cp "$STAGING/bindings/GitTermCoreFFI.h" "$STAGING/headers/"
cp "$STAGING/bindings/GitTermCoreFFI.modulemap" "$STAGING/headers/module.modulemap"
xcodebuild -create-xcframework \
    -library "$CARGO_TARGET_DIR/aarch64-apple-ios/release/libgitterm_mobile.a" -headers "$STAGING/headers" \
    -library "$CARGO_TARGET_DIR/aarch64-apple-ios-sim/release/libgitterm_mobile.a" -headers "$STAGING/headers" \
    -output "$STAGING/GitTermCore.xcframework"
ditto "$STAGING/GitTermCore.xcframework" "$OUTPUT/GitTermCore.xcframework"
cp "$STAGING/bindings/GitTermCore.swift" "$OUTPUT/GitTermCore.swift"
echo "Created $OUTPUT/GitTermCore.xcframework and $OUTPUT/GitTermCore.swift"
