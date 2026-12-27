#!/bin/bash
# Verify a packaged app without executing it. macOS command tools only.
set -euo pipefail
die() { echo "verify-gpui-bundle: $*" >&2; exit 1; }
ROLLBACK=false
AGENT_OWNS_STT=false
if [ "${1:-}" = --rollback ]; then
    ROLLBACK=true
    shift
fi
if [ "${1:-}" = --agent-owned-stt ]; then
    AGENT_OWNS_STT=true
    shift
fi
[ "$#" -eq 1 ] || die "Usage: $0 [--rollback|--agent-owned-stt] <GitTerm GPUI.app>"
APP=$1
PLIST="$APP/Contents/Info.plist"
[ -f "$PLIST" ] || die "Missing Info.plist: $APP"
read_key() {
    local value
    value=$(/usr/libexec/PlistBuddy -c "Print :$1" "$PLIST") || die "Missing $1: $APP"
    [ -n "$value" ] || die "Empty $1: $APP"
    printf '%s\n' "$value"
}
[ "$(read_key CFBundleIdentifier)" = com.cree8.gitterm.gpui ] || die "Wrong bundle identifier: $APP"
EXECUTABLE=$(read_key CFBundleExecutable)
[ "$EXECUTABLE" = gitterm-gpui ] || die "Unexpected executable: $EXECUTABLE"
BINARY="$APP/Contents/MacOS/$EXECUTABLE"
[ -f "$BINARY" ] && [ ! -L "$BINARY" ] && [ -x "$BINARY" ] || die "Missing executable: $BINARY"
LEGACY=$(find "$APP" \( -name gitterm-v6 -o -name gitterm-v6-bin -o -name 'GitTerm V6' -o -name 'GitTerm V6.app' -o -name gitterm-v6.exe \) -print -quit) || die "Cannot inspect bundle contents: $APP"
[ -z "$LEGACY" ] || die "Legacy Iced entry found: $LEGACY"
# Rollback can restore the original signed GPUI 0.0.0 bundle, which predates
# the full set of release metadata and the bundled agent.
if [ "$ROLLBACK" = true ]; then
    codesign --verify --deep --strict "$APP" || die "Invalid rollback signature: $APP"
    exit 0
fi
for key in CFBundleName CFBundleIconFile LSMinimumSystemVersion NSMicrophoneUsageDescription; do
    read_key "$key" > /dev/null
done
[ "$(read_key CFBundlePackageType)" = APPL ] || die "Not an application: $APP"
VERSION=$(read_key CFBundleVersion)
SHORT_VERSION=$(read_key CFBundleShortVersionString)
[ "$VERSION" != 0.0.0 ] && [ "$SHORT_VERSION" != 0.0.0 ] || die "Placeholder version: $APP"
lipo "$BINARY" -verify_arch arm64 || die "Executable must contain arm64: $BINARY"
AGENT="$APP/Contents/MacOS/gitterm-v6-agent"
[ -f "$AGENT" ] && [ ! -L "$AGENT" ] && [ -x "$AGENT" ] || die "Missing bundled agent: $APP"
# Inspect every Mach-O image without running it. Absolute non-system links are
# rejected; dyld-relative links must resolve to a file inside this bundle.
while IFS= read -r -d '' image; do
    description=$(file -b "$image")
    case "$description" in *Mach-O*) ;; *) continue ;; esac
    deps=$(otool -L "$image") || die "Could not inspect linked libraries: $image"
    while IFS= read -r dependency; do
        dependency=${dependency#"$image:"}
        dependency=${dependency#"$(basename "$image"):"}
        dependency=$(printf '%s\n' "$dependency" | sed -E 's/^[[:space:]]+//; s/ \(compatibility version.*$//')
        [ -n "$dependency" ] || continue
        case "$dependency" in
            /usr/lib/*|/System/Library/*) ;;
            "$APP"/*) [ -e "$dependency" ] || die "Missing bundled library $dependency (linked by $image)" ;;
            @loader_path/*)
                resolved="$(dirname "$image")/${dependency#@loader_path/}"
                [ -e "$resolved" ] || die "Library escapes bundle or is missing: $dependency (linked by $image)"
                ;;
            @executable_path/*)
                resolved="$APP/Contents/MacOS/${dependency#@executable_path/}"
                [ -e "$resolved" ] || die "Library escapes bundle or is missing: $dependency (linked by $image)"
                ;;
            @rpath/*)
                suffix=${dependency#@rpath/}
                if ! find "$APP" -type f -path "*/$suffix" -print -quit | grep -q .; then
                    die "Library does not resolve inside bundle: $dependency (linked by $image)"
                fi
                ;;
            *) die "External linked library: $dependency (linked by $image)" ;;
        esac
    done < <(printf '%s\n' "$deps" | tail -n +2)
done < <(find "$APP" -type f -print0)
ICON=$(read_key CFBundleIconFile)
case "$ICON" in */*|.|..) die "Invalid icon name: $ICON" ;; esac
case "$ICON" in *.icns) ;; *) ICON="$ICON.icns" ;; esac
[ -s "$APP/Contents/Resources/$ICON" ] || die "Missing icon: $ICON"
codesign --verify --deep --strict "$APP" || die "Invalid code signature: $APP"
# Installers use the signed bundle's ownership marker for format selection.
if [ "$(/usr/libexec/PlistBuddy -c 'Print :GitTermAgentOwnsDictation' "$PLIST" 2>/dev/null)" = true ]; then
    AGENT_OWNS_STT=true
fi
SYMBOLS=$(mktemp "${TMPDIR:-/tmp}/gitterm-gpui-symbols.XXXXXX")
trap 'rm -f "$SYMBOLS"' EXIT
if [ "$AGENT_OWNS_STT" = true ]; then
    VOICE='[[:space:]]_(whisper_init|whisper_full|ggml_init)'
    nm -arch arm64 -a "$BINARY" > "$SYMBOLS" || die "Cannot inspect desktop symbols"
    [ -s "$SYMBOLS" ] || die "No desktop symbols were inspected"
    if grep -Eq "$VOICE" "$SYMBOLS"; then
        die "Desktop contains Whisper inference symbols: $BINARY"
    fi
    nm -arch arm64 -a -U "$AGENT" > "$SYMBOLS" || die "Cannot inspect agent symbols"
    # The pinned whisper-rs binding uses a separate state for each job.
    # An undefined import is not evidence that the implementation ships.
    for symbol in whisper_init_from_file_with_params_no_state whisper_full_with_state ggml_init; do
        grep -Eq "[[:space:]]_${symbol}$" "$SYMBOLS" || die "Agent lacks $symbol symbols"
    done
    for executable in "$BINARY" "$AGENT"; do
        entitlements=$(codesign -d --entitlements - "$executable" 2>/dev/null) ||
            die "Cannot read entitlements: $executable"
        [ -z "$entitlements" ] || die "Unexpected entitlements: $executable"
    done
    model=$(find "$APP" -name '*.bin' -print -quit) || die "Cannot inspect model files"
    [ -z "$model" ] || die "Model file in bundle: $model"
elif nm -arch arm64 -g "$BINARY" > "$SYMBOLS" 2>/dev/null && [ -s "$SYMBOLS" ]; then
    grep -E '[[:space:]]_whisper_(full|init_from_file)' "$SYMBOLS" > /dev/null || die "Missing stt/whisper symbols: $BINARY"
    echo "STT: whisper symbols present"
else
    echo "STT: symbol table unavailable; feature not checked" >&2
fi
echo "Verified $APP: $SHORT_VERSION ($VERSION)"
