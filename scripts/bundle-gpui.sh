#!/bin/bash
# Build the macOS desktop and its companion agent into a signed app.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
cd "$PROJECT_DIR"
if [ "$(uname -s)" != Darwin ]; then
    echo "GitTerm GPUI packaging requires macOS" >&2
    exit 1
fi
TARGET_DIR="${CARGO_TARGET_DIR:-$PROJECT_DIR/gpui/target}"
DEST="$TARGET_DIR/GitTerm GPUI.app"
VERSION=$(awk '/^\[package\]/{package=1; next} /^\[/{package=0} package && /^version = /{gsub(/"/, "", $3); print $3; exit}' gpui/Cargo.toml)
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && "$VERSION" != 0.0.0 ]] || {
    echo "gpui/Cargo.toml must have a non-placeholder package version" >&2
    exit 1
}
BUILD_VERSION=$(git rev-parse --short HEAD)
GIT_STATUS=$(git status --porcelain --untracked-files=normal)
if [ -n "$GIT_STATUS" ]; then
    BUILD_VERSION="$BUILD_VERSION-dirty"
fi
BUILD_VERSION="$BUILD_VERSION+$(date -u +%Y%m%dT%H%M%SZ)"
export CARGO_BUILD_JOBS=4
AGENT_VERSION=$(awk '/^version = /{gsub(/"/, "", $3); print $3; exit}' Cargo.toml)
export GITTERM_V6_AGENT_BUILD_VERSION="$AGENT_VERSION+$(git show -s --format=%ct HEAD).$(git rev-parse --short HEAD)"
nice -n 19 "$SCRIPT_DIR/cargo.sh" build --manifest-path "$PROJECT_DIR/gpui/Cargo.toml" --release --locked --features stt
# Build from this checkout into its own root target, never a shared worker target.
AGENT_TARGET_DIR="$PROJECT_DIR/target"
CARGO_TARGET_DIR="$AGENT_TARGET_DIR" nice -n 19 "$SCRIPT_DIR/cargo.sh" build --release --locked --bin gitterm-v6-agent -j 4
# Stage a fresh bundle so a rebuild cannot ship obsolete executables.
STAGE=$(mktemp -d "$TARGET_DIR/.gitterm-gpui-bundle.XXXXXX")
trap 'rm -rf -- "$STAGE"' EXIT
APP_DIR="$STAGE/GitTerm GPUI.app"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "$TARGET_DIR/release/gitterm-gpui" "$APP_DIR/Contents/MacOS/gitterm-gpui"
cp "$AGENT_TARGET_DIR/release/gitterm-v6-agent" "$APP_DIR/Contents/MacOS/gitterm-v6-agent"
cp "$PROJECT_DIR/assets/icon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
# The native standard About panel reads these same two version keys.
cat > "$APP_DIR/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>GitTerm GPUI</string>
    <key>CFBundleIdentifier</key><string>com.cree8.gitterm.gpui</string>
    <key>CFBundleVersion</key><string>$BUILD_VERSION</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleExecutable</key><string>gitterm-gpui</string>
    <key>GitTermAgentTaskStoreVersion</key><integer>1</integer>
    <key>GitTermAgentOwnsDictation</key><true/>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSMicrophoneUsageDescription</key>
    <string>GitTerm GPUI uses the microphone for speech-to-text input to the terminal.</string>
</dict>
</plist>
PLIST
codesign --force --deep -s - "$APP_DIR"
"$SCRIPT_DIR/verify-gpui-bundle.sh" --agent-owned-stt "$APP_DIR"
rm -rf -- "$DEST"
mv -- "$APP_DIR" "$DEST"
echo "App bundle created at: $DEST"
