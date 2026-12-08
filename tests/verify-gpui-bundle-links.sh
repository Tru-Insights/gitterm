#!/bin/bash
# Exercises the verifier's link boundary without compiling or executing Mach-O.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP=$(mktemp -d -t gitterm-bundle-links.XXXXXX)
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin" "$TMP/Good.app/Contents/MacOS" "$TMP/Good.app/Contents/Resources"
export TEST_BUNDLE_ROOT="$TMP"
cat > "$TMP/bin/mock" <<'MOCK'
#!/bin/bash
set -eu
case "$(basename "$0")" in
    file) echo 'Mach-O 64-bit executable arm64' ;;
    otool)
        image=$2
        echo "$image:"
        if [ -f "$TEST_BUNDLE_ROOT/external" ] && [ "$image" = "$TEST_BUNDLE_ROOT/Good.app/Contents/MacOS/gitterm-gpui" ]; then
            echo '/opt/homebrew/opt/openssl/lib/libssl.dylib (compatibility version 1.0.0, current version 1.0.0)'
        else
            echo '/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1.0.0)'
        fi
        ;;
    lipo|codesign) exit 0 ;;
    nm) echo '0000000100000000 T _whisper_init_from_file' ;;
    *) exit 2 ;;
esac
MOCK
chmod +x "$TMP/bin/mock"
for tool in file otool lipo codesign nm; do ln -s mock "$TMP/bin/$tool"; done
export PATH="$TMP/bin:$PATH"
APP="$TMP/Good.app"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleName</key><string>GitTerm GPUI</string>
<key>CFBundleIdentifier</key><string>com.cree8.gitterm.gpui</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1.0.0</string>
<key>CFBundleShortVersionString</key><string>1.0.0</string>
<key>CFBundleExecutable</key><string>gitterm-gpui</string>
<key>CFBundleIconFile</key><string>AppIcon</string>
<key>LSMinimumSystemVersion</key><string>13.0</string>
<key>NSMicrophoneUsageDescription</key><string>Dictation</string>
</dict></plist>
PLIST
printf '#!/bin/sh\n' > "$APP/Contents/MacOS/gitterm-gpui"
printf '#!/bin/sh\n' > "$APP/Contents/MacOS/gitterm-v6-agent"
chmod +x "$APP/Contents/MacOS/gitterm-gpui" "$APP/Contents/MacOS/gitterm-v6-agent"
echo icon > "$APP/Contents/Resources/AppIcon.icns"
"$ROOT/scripts/verify-gpui-bundle.sh" "$APP" >/dev/null
touch "$TMP/external"
if "$ROOT/scripts/verify-gpui-bundle.sh" "$APP" >"$TMP/out" 2>&1; then
    echo 'Verifier accepted a Homebrew-linked binary' >&2
    exit 1
fi
grep -F 'External linked library: /opt/homebrew/opt/openssl/lib/libssl.dylib' "$TMP/out" >/dev/null
echo 'Bundle link verification regression checks passed'
