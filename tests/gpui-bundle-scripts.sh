#!/bin/bash
# No GPUI app is built/launched, and no real Applications dir is used.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")/../scripts" && pwd)"
TEST_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/gitterm-gpui-package-test.XXXXXX")
TEST_ROOT=$(cd "$TEST_ROOT" && pwd -P)
trap 'rm -rf -- "$TEST_ROOT"' EXIT
export GITTERM_GPUI_INSTALL_DIR="$TEST_ROOT/Applications with spaces"
export GITTERM_V6_CONFIG_DIR="$TEST_ROOT/desktop"
export GITTERM_V6_AGENT_CONFIG_DIR="$TEST_ROOT/agent"
export GPUI_TEST_ROOT=$TEST_ROOT
export HOME="$TEST_ROOT/home"
mkdir -p "$HOME" "$TEST_ROOT/bin" "$TEST_ROOT/fixtures"
# Mock external checks via PATH, never via a production skip/bypass flag.
cat > "$TEST_ROOT/bin/mock" <<'MOCK'
#!/bin/bash
set -eu
case "$(basename "$0")" in
    sleep)
        printf '{"version":1,"active":true}\n' > "$GITTERM_V6_AGENT_CONFIG_DIR/.task-store-handoff.json"
        ;;
    open)
        /usr/bin/plutil -extract active raw -expect bool "$GITTERM_V6_AGENT_CONFIG_DIR/.task-store-handoff.json" > "$GPUI_TEST_ROOT/opened"
        [ "$(cat "$GPUI_TEST_ROOT/opened")" = true ]
        ;;

    ps)
        [ ! -f "$GPUI_TEST_ROOT/ps-fail" ] || exit 1
        cat "$GPUI_TEST_ROOT/processes"
        ;;
    ditto)
        if [ -f "$GPUI_TEST_ROOT/copy-fail" ]; then echo 'Fixture copy failed' >&2; exit 1; fi
        /usr/bin/ditto "$@"
        if [ -f "$GPUI_TEST_ROOT/running-on-copy" ]; then echo '/tmp/gitterm-gpui' > "$GPUI_TEST_ROOT/processes"; fi
        ;;
    codesign)
        for app; do :; done
        if [ "$1" = --force ]; then touch "$app/signed"; exit; fi
        if [ "$1" = -d ]; then [ -x "$app" ]; exit; fi
        [ -f "$app/signed" ] || exit 1
        if [ -f "$GPUI_TEST_ROOT/final-sign-fail" ] && [ "$app" = "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.app" ]; then
            echo 'Fixture signature verification failed' >&2
            exit 1
        fi
        ;;
    lipo)
        [ -f "$(dirname "$1")/arm64" ] || grep -Fxq release-gpui-fixture "$1"
        ;;
    nm)
        for binary; do :; done
        if [ -f "$(dirname "$binary")/stripped" ]; then exit 1; fi
        if grep -Fxq release-agent-fixture "$binary"; then
            printf '0000000100000000 T _%s\n' whisper_init_from_file_with_params_no_state whisper_full_with_state ggml_init
        elif [ -f "$(dirname "$binary")/stt" ]; then
            echo '0000000100000000 T _whisper_init_from_file_with_params'
        else
            echo '0000000100000000 T _main'
        fi
        ;;
esac
MOCK
chmod +x "$TEST_ROOT/bin/mock"
for tool in ps ditto codesign lipo nm open sleep; do ln -s mock "$TEST_ROOT/bin/$tool"; done
export PATH="$TEST_ROOT/bin:$PATH"
: > "$TEST_ROOT/processes"
fail() { echo "FAIL: $*" >&2; cat "$TEST_ROOT/failure.log" >&2; exit 1; }
expect_failure() {
    local expected=$1
    shift
    if "$@" > "$TEST_ROOT/failure.log" 2>&1; then fail "Unexpected success: $*"; fi
    grep -Fq -- "$expected" "$TEST_ROOT/failure.log" || fail "Expected '$expected' from: $*"
}
make_app() {
    local app=$1 version=$2
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleName</key><string>GitTerm GPUI</string>
<key>CFBundleIdentifier</key><string>com.cree8.gitterm.gpui</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>$version</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
<key>CFBundleExecutable</key><string>gitterm-gpui</string>
<key>CFBundleIconFile</key><string>AppIcon</string>
<key>LSMinimumSystemVersion</key><string>13.0</string>
<key>NSMicrophoneUsageDescription</key><string>Dictation</string>
</dict></plist>
PLIST
    echo 'fixture, never executed' > "$app/Contents/MacOS/gitterm-gpui"
    chmod +x "$app/Contents/MacOS/gitterm-gpui"
    cat > "$app/Contents/MacOS/gitterm-v6-agent" <<'AGENT'
#!/bin/bash
set -eu
[ "$HOME" = "$GPUI_TEST_ROOT/home" ]
case "$1" in
    quit-iced-for-install)
        [ "$#" -eq 1 ]
        printf '%s\n' quit >> "$GPUI_TEST_ROOT/retirement.log"
        if [ -f "$GPUI_TEST_ROOT/stalled-iced" ]; then
            echo "Iced PID 602 has not exited. Quit normally and retry the installer." >&2
            exit 1
        fi
        ;;
    retire-iced-launches)
        [ "$#" -eq 2 ] && [ "$2" = "$GITTERM_GPUI_INSTALL_DIR" ]
        [ "${0%/*/*/*}" = "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.app" ]
        printf '%s\n' unregister >> "$GPUI_TEST_ROOT/retirement.log"
        if [ -f "$GPUI_TEST_ROOT/retire-fail" ]; then
            echo 'Fixture could not retire GitTerm V6' >&2
            exit 1
        fi
        ;;
    update)
        shift
        [ "$1" = --package ] && [ "$2" = "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.app" ]
        shift 2
        printf '%s\n' "$@" > "$GPUI_TEST_ROOT/update-flags"
        mode=first
        if [ -f "$GPUI_TEST_ROOT/update-mode" ]; then mode=$(cat "$GPUI_TEST_ROOT/update-mode"); fi
        case "$mode" in
            first) echo install >> "$GPUI_TEST_ROOT/update-actions"; echo "done fixture" ;;
            busy)
                echo transition >> "$GPUI_TEST_ROOT/update-actions"
                echo "The agent has 1 open terminal. Rerun the installer with --restart-agent to end that work." >&2
                exit 3
                ;;
            lifecycle)
                echo RequestUpdate >> "$GPUI_TEST_ROOT/update-actions"
                echo "done fixture"
                ;;
            failed|rolled_back)
                echo "$mode: fixture startup failure" >&2
                exit 1
                ;;
            refused)
                if ! printf '%s\n' "$@" | grep -Fxq -- --retry-failed-package; then
                    echo "package_failed_before fixture" >&2
                    exit 1
                fi
                echo "done fixture"
                ;;
            *) exit 1 ;;
        esac
        ;;
    rollback-installed)
        if [ "${2:-}" = --before-done ]; then
            if grep -Fxq done "$GPUI_TEST_ROOT/update-mode"; then
                echo "Transition rollback is refused after done" >&2
                exit 1
            fi
            echo before-done >> "$GPUI_TEST_ROOT/update-actions"
        fi
        printf '%s\n' rollback >> "$GPUI_TEST_ROOT/update-actions"
        echo "rolled_back fixture"
        ;;
    *) exit 1 ;;
esac
AGENT
    chmod +x "$app/Contents/MacOS/gitterm-v6-agent"
    echo icon > "$app/Contents/Resources/AppIcon.icns"
    touch "$app/signed" "$app/Contents/MacOS/arm64" "$app/Contents/MacOS/stt"
}
installed_version() {
    /usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.app/Contents/Info.plist"
}
assert_version() { [ "$(installed_version)" = "$1" ] || fail "Expected installed $1"; }
backup_count() {
    local apps=("$GITTERM_GPUI_INSTALL_DIR"/GitTerm\ GPUI.prev-*.app)
    echo "${#apps[@]}"
}
shopt -s nullglob
for version in one two three four five six; do make_app "$TEST_ROOT/fixtures/$version.app" "$version"; done
INSTALL="$SCRIPT_DIR/install-gpui.sh"
VERIFY="$SCRIPT_DIR/verify-gpui-bundle.sh"
expect_failure 'No previous GPUI bundle' "$INSTALL" --rollback
"$INSTALL" "$TEST_ROOT/fixtures/one.app"
assert_version one
mkdir "$GITTERM_GPUI_INSTALL_DIR/.gitterm-gpui-install.lock"
expect_failure 'Another install is active' "$INSTALL" "$TEST_ROOT/fixtures/two.app"
assert_version one
rmdir "$GITTERM_GPUI_INSTALL_DIR/.gitterm-gpui-install.lock"
"$INSTALL" "$TEST_ROOT/fixtures/two.app" > "$TEST_ROOT/install.log"
grep -F 'one -> two' "$TEST_ROOT/install.log" > /dev/null
assert_version two
[ -d "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.prev-one.app" ] || fail 'Missing first backup'
"$INSTALL" --rollback
assert_version one
[ -d "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.prev-two.app" ] || fail 'Rollback discarded displaced build'
for version in three four five six; do "$INSTALL" "$TEST_ROOT/fixtures/$version.app" > /dev/null; done
[ "$(backup_count)" -eq 3 ] || fail 'Retention must keep exactly three'
[ ! -e "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.prev-one.app" ] || fail 'Oldest backup retained'
[ ! -e "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.prev-two.app" ] || fail 'Old backup retained'
"$INSTALL" --rollback > /dev/null
assert_version five
# Reinstall a version already in the backup list: preserve both copies.
"$INSTALL" "$TEST_ROOT/fixtures/five.app" > /dev/null
"$INSTALL" "$TEST_ROOT/fixtures/five.app" > /dev/null
[ "$(backup_count)" -eq 3 ] || fail 'Duplicate version retention failed'

for process in '/tmp/elsewhere/gitterm-gpui' '/tmp/Other/GitTerm GPUI.app/Contents/MacOS/gitterm-gpui' 'gitterm-gpui'; do
    echo "$process" > "$TEST_ROOT/processes"
    for argument in "$TEST_ROOT/fixtures/six.app" --rollback; do
        expect_failure 'GitTerm GPUI is running' "$INSTALL" "$argument"
        assert_version five
    done
done
: > "$TEST_ROOT/processes"
for failure in ps-fail copy-fail final-sign-fail running-on-copy; do
    case "$failure" in
        ps-fail) message='Cannot inspect running processes' ;;
        copy-fail) message='Fixture copy failed' ;;
        final-sign-fail) message='Fixture signature verification failed' ;;
        running-on-copy) message='GitTerm GPUI is running' ;;
    esac
    touch "$TEST_ROOT/$failure"
    expect_failure "$message" "$INSTALL" "$TEST_ROOT/fixtures/six.app"
    assert_version five
    rm "$TEST_ROOT/$failure"
    : > "$TEST_ROOT/processes"
done
# A failed rollback must preserve both the installed app and rollback source.
touch "$TEST_ROOT/final-sign-fail"
before=$(backup_count)
expect_failure 'Fixture signature verification failed' "$INSTALL" --rollback
assert_version five
[ "$(backup_count)" -eq "$before" ] || fail 'Failed rollback lost backup'
rm "$TEST_ROOT/final-sign-fail"
: > "$TEST_ROOT/retirement.log"
touch "$TEST_ROOT/stalled-iced"
expect_failure 'Iced PID 602 has not exited. Quit normally and retry the installer.' "$INSTALL" "$TEST_ROOT/fixtures/six.app"
[ "$(cat "$TEST_ROOT/retirement.log")" = quit ] || fail 'Retired a launch path while Iced was running'
assert_version five
rm "$TEST_ROOT/stalled-iced"
: > "$TEST_ROOT/retirement.log"
"$INSTALL" "$TEST_ROOT/fixtures/six.app" > /dev/null
assert_version six
[ "$(cat "$TEST_ROOT/retirement.log")" = "$(printf 'quit\nunregister')" ] || fail 'Missing Iced retirement checks'

touch "$TEST_ROOT/retire-fail"
"$INSTALL" "$TEST_ROOT/fixtures/six.app" > "$TEST_ROOT/install.log" 2>&1
grep -Fq 'Warning: could not complete GitTerm V6 retirement' "$TEST_ROOT/install.log" || fail 'Missing retirement warning'
assert_version six
[ "$(backup_count)" -eq 3 ] || fail 'Retirement failure skipped backup pruning'
rm "$TEST_ROOT/retire-fail"

# A completed or pending task cutover rejects both installing and rolling
# back to a legacy bundle. A compatible signed bundle is still installable.
mkdir "$GITTERM_V6_CONFIG_DIR"
touch "$GITTERM_V6_CONFIG_DIR/.agent-task-cutover"
for argument in "$TEST_ROOT/fixtures/five.app" --rollback; do
    expect_failure 'agent owns this installation' "$INSTALL" "$argument"
    assert_version six
done
COMPATIBLE="$TEST_ROOT/fixtures/compatible.app"
make_app "$COMPATIBLE" compatible
/usr/libexec/PlistBuddy -c 'Add :GitTermAgentTaskStoreVersion integer 1' "$COMPATIBLE/Contents/Info.plist"
"$INSTALL" "$COMPATIBLE" > /dev/null
assert_version compatible
[ ! -e "$TEST_ROOT/opened" ] || fail 'Install without --launch opened GPUI'
mkdir "$GITTERM_V6_AGENT_CONFIG_DIR"
printf '{"version":1,"active":false}\n' > "$GITTERM_V6_AGENT_CONFIG_DIR/.task-store-handoff.json"
"$INSTALL" --launch "$COMPATIBLE" > /dev/null
[ "$(cat "$TEST_ROOT/opened")" = true ] || fail 'GPUI did not wait for the active receipt'
rm "$GITTERM_V6_CONFIG_DIR/.agent-task-cutover"
"$INSTALL" "$TEST_ROOT/fixtures/six.app" > /dev/null
assert_version six

GOOD="$TEST_ROOT/fixtures/six.app"
for key in CFBundleName CFBundleIdentifier CFBundlePackageType CFBundleVersion CFBundleShortVersionString CFBundleExecutable CFBundleIconFile LSMinimumSystemVersion NSMicrophoneUsageDescription; do
    /usr/bin/ditto "$GOOD" "$TEST_ROOT/bad.app"
    /usr/libexec/PlistBuddy -c "Delete :$key" "$TEST_ROOT/bad.app/Contents/Info.plist"
    expect_failure "Missing $key:" "$VERIFY" "$TEST_ROOT/bad.app"
    rm -rf "$TEST_ROOT/bad.app"
done
for key in CFBundleVersion CFBundleShortVersionString; do
    /usr/bin/ditto "$GOOD" "$TEST_ROOT/bad.app"
    /usr/libexec/PlistBuddy -c "Set :$key 0.0.0" "$TEST_ROOT/bad.app/Contents/Info.plist"
    expect_failure 'Placeholder version' "$VERIFY" "$TEST_ROOT/bad.app"
    rm -rf "$TEST_ROOT/bad.app"
done
for missing in signed Contents/MacOS/gitterm-gpui Contents/MacOS/gitterm-v6-agent Contents/MacOS/arm64 Contents/MacOS/stt Contents/Resources/AppIcon.icns; do
    case "$missing" in
        signed) message='Invalid code signature' ;;
        */gitterm-gpui) message='Missing executable' ;;
        */gitterm-v6-agent) message='Missing bundled agent' ;;
        */arm64) message='Executable must contain arm64' ;;
        */stt) message='Missing stt/whisper symbols' ;;
        */AppIcon.icns) message='Missing icon' ;;
    esac
    /usr/bin/ditto "$GOOD" "$TEST_ROOT/bad.app"
    rm "$TEST_ROOT/bad.app/$missing"
    expect_failure "$message" "$VERIFY" "$TEST_ROOT/bad.app"
    expect_failure "$message" "$INSTALL" "$TEST_ROOT/bad.app"
    assert_version six
    rm -rf "$TEST_ROOT/bad.app"
done
for legacy in gitterm-v6 gitterm-v6-bin 'GitTerm V6' gitterm-v6.exe; do
    /usr/bin/ditto "$GOOD" "$TEST_ROOT/bad.app"
    touch "$TEST_ROOT/bad.app/Contents/MacOS/$legacy"
    chmod +x "$TEST_ROOT/bad.app/Contents/MacOS/$legacy"
    expect_failure 'Legacy Iced entry found' "$VERIFY" "$TEST_ROOT/bad.app"
    expect_failure 'Legacy Iced entry found' "$VERIFY" --rollback "$TEST_ROOT/bad.app"
    expect_failure 'Legacy Iced entry found' "$INSTALL" "$TEST_ROOT/bad.app"
    assert_version six
    rm -rf "$TEST_ROOT/bad.app"
done
touch "$GOOD/Contents/MacOS/stripped"
"$VERIFY" "$GOOD" > /dev/null 2> "$TEST_ROOT/stt.log"
grep -F 'feature not checked' "$TEST_ROOT/stt.log" > /dev/null

# Exercise the real packaging/stamping script in a disposable Git repository,
# with only Cargo and platform checks mocked (no release compilation).
REPO="$TEST_ROOT/repo"
mkdir -p "$REPO/scripts" "$REPO/gpui" "$REPO/assets"
cp "$SCRIPT_DIR/bundle.sh" "$SCRIPT_DIR/bundle-gpui.sh" "$SCRIPT_DIR/verify-gpui-bundle.sh" "$REPO/scripts/"
printf '[package]\nversion = "0.1.0"\n' > "$REPO/gpui/Cargo.toml"
printf '[package]\nversion = "6.0.0"\n' > "$REPO/Cargo.toml"
echo icon > "$REPO/assets/icon.icns"
cat > "$REPO/scripts/cargo.sh" <<'CARGO'
#!/bin/bash
set -eu
[[ " $* " = *' --release '* && " $* " = *' --locked '* ]]
[ "$CARGO_BUILD_JOBS" = 4 ]
mkdir -p "$CARGO_TARGET_DIR/release"
if [[ " $* " = *' --bin gitterm-v6-agent '* ]]; then
    [ "$CARGO_TARGET_DIR" = "$PWD/target" ]
    echo release-agent-fixture > "$CARGO_TARGET_DIR/release/gitterm-v6-agent"
    chmod +x "$CARGO_TARGET_DIR/release/gitterm-v6-agent"
else
    [[ " $* " = *" --manifest-path $PWD/gpui/Cargo.toml "* && " $* " = *' --features stt '* ]]
    echo release-gpui-fixture > "$CARGO_TARGET_DIR/release/gitterm-gpui"
    chmod +x "$CARGO_TARGET_DIR/release/gitterm-gpui"
fi
CARGO
chmod +x "$REPO/scripts/cargo.sh"
git -C "$REPO" init -q
git -C "$REPO" add .
git -C "$REPO" -c user.name='Package Test' -c user.email='noreply@example.com' -c core.hooksPath=/dev/null commit -qm 'Fixture'
export CARGO_TARGET_DIR="$TEST_ROOT/target"
"$REPO/scripts/bundle.sh" > /dev/null
PLIST="$CARGO_TARGET_DIR/GitTerm GPUI.app/Contents/Info.plist"
STAMP=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$PLIST")
SHA=$(git -C "$REPO" rev-parse --short HEAD)
[[ "$STAMP" =~ ^$SHA\+[0-9]{8}T[0-9]{6}Z$ ]] || fail "Bad clean build stamp: $STAMP"
echo dirty >> "$REPO/assets/icon.icns"
touch "$CARGO_TARGET_DIR/GitTerm GPUI.app/Contents/MacOS/gitterm-v6-bin"
"$REPO/scripts/bundle.sh" > /dev/null
STAMP=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$PLIST")
[[ "$STAMP" =~ ^$SHA-dirty\+[0-9]{8}T[0-9]{6}Z$ ]] || fail "Bad dirty build stamp: $STAMP"

# Archive the same bundle and layout published by the macOS release job.
ARCHIVE="$TEST_ROOT/GitTerm-GPUI-aarch64-apple-darwin.app.zip"
BUNDLE="$CARGO_TARGET_DIR/GitTerm GPUI.app"
/usr/bin/ditto -c -k --keepParent "$BUNDLE" "$ARCHIVE"
/usr/bin/ditto -x -k "$ARCHIVE" "$TEST_ROOT/unpacked"
RELEASE="$TEST_ROOT/unpacked/GitTerm GPUI.app"
[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$RELEASE/Contents/Info.plist")" = gitterm-gpui ]
[ "$(ls -1 "$RELEASE/Contents/MacOS")" = "$(printf 'gitterm-gpui\ngitterm-v6-agent')" ]
[ ! -e "$CARGO_TARGET_DIR/GitTerm V6.app" ]
[ "$(/usr/libexec/PlistBuddy -c 'Print :GitTermAgentOwnsDictation' "$RELEASE/Contents/Info.plist")" = true ]
"$VERIFY" "$RELEASE" > /dev/null
touch "$RELEASE/Contents/MacOS/stt"
expect_failure 'Desktop contains Whisper inference symbols' "$VERIFY" "$RELEASE"
rm "$RELEASE/Contents/MacOS/stt"


# Smoke-test the actual macOS lipo/nm/codesign commands with a tiny arm64 Mach-O
# fixture, ad-hoc signed without a signing identity/keychain. Never execute it.
REAL="$TEST_ROOT/real.app"
make_app "$REAL" real
rm "$REAL/signed" "$REAL/Contents/MacOS/arm64" "$REAL/Contents/MacOS/stt"
cat > "$TEST_ROOT/fixture.c" <<'C'
void whisper_init_from_file(void) {}
int main(void) { return 0; }
C
/usr/bin/clang -arch arm64 "$TEST_ROOT/fixture.c" -o "$REAL/Contents/MacOS/gitterm-gpui"
/usr/bin/codesign --force --deep -s - "$REAL"
PATH=/usr/bin:/bin:/usr/sbin:/sbin "$VERIFY" "$REAL"
# A failed first install leaves no incomplete installed app.
export GITTERM_GPUI_INSTALL_DIR="$TEST_ROOT/empty-install"
touch "$TEST_ROOT/final-sign-fail"
expect_failure 'Fixture signature verification failed' "$INSTALL" "$TEST_ROOT/fixtures/one.app"
[ ! -e "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.app" ] || fail 'Failed first install retained app'
rm "$TEST_ROOT/final-sign-fail"
# The first versioned deployment must be able to restore the old 0.0.0 app.
export GITTERM_GPUI_INSTALL_DIR="$TEST_ROOT/legacy-install"
make_app "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.app" 0.0.0
rm "$GITTERM_GPUI_INSTALL_DIR/GitTerm GPUI.app/Contents/MacOS/gitterm-v6-agent"
"$INSTALL" "$TEST_ROOT/fixtures/one.app" > /dev/null
"$INSTALL" --rollback > /dev/null
assert_version 0.0.0
echo 'PASS: GPUI packaging, verification, install, retention, rollback and refusal/failure paths'

# The bundle is committed before agent maintenance starts.
install_script_updates_agent() {
    local app="$TEST_ROOT/fixtures/update.app"
    make_app "$app" 101
    : > "$TEST_ROOT/update-actions"
    printf 'first\n' > "$TEST_ROOT/update-mode"
    "$SCRIPT_DIR/install-gpui.sh" "$app" > "$TEST_ROOT/update.log"
    grep -Fxq install "$TEST_ROOT/update-actions"
    grep -Fxq 'done fixture' "$TEST_ROOT/update.log"
    printf 'busy\n' > "$TEST_ROOT/update-mode"
    local busy_status=0
    "$SCRIPT_DIR/install-gpui.sh" "$app" > "$TEST_ROOT/update.log" 2>&1 || busy_status=$?
    [ "$busy_status" -eq 3 ] || fail "Expected an older busy agent to exit 3, got $busy_status"
    grep -Fq '1 open terminal' "$TEST_ROOT/update.log"
    rm -f "$TEST_ROOT/opened"
    busy_status=0
    "$SCRIPT_DIR/install-gpui.sh" --launch "$app" > "$TEST_ROOT/update.log" 2>&1 || busy_status=$?
    [ "$busy_status" -eq 3 ] || fail "Expected --launch with a busy agent to exit 3, got $busy_status"
    [ -e "$TEST_ROOT/opened" ] || fail 'A waiting agent update kept --launch from opening GPUI'
    grep -Fq -- '--restart-agent' "$TEST_ROOT/update.log"
    grep -Fxq transition "$TEST_ROOT/update-actions"
    assert_version 101
    printf 'lifecycle\n' > "$TEST_ROOT/update-mode"
    "$SCRIPT_DIR/install-gpui.sh" --restart-agent "$app" > "$TEST_ROOT/update.log"
    grep -Fxq RequestUpdate "$TEST_ROOT/update-actions"
    grep -Fxq -- --restart-agent "$TEST_ROOT/update-flags"
    grep -Fxq 'done fixture' "$TEST_ROOT/update.log"
    local result
    for result in failed rolled_back refused; do
        printf '%s\n' "$result" > "$TEST_ROOT/update-mode"
        expect_failure "GitTerm GPUI installed successfully. The agent update failed." \
            "$SCRIPT_DIR/install-gpui.sh" "$app"
        assert_version 101
    done
    grep -Fq package_failed_before "$TEST_ROOT/failure.log"
    "$SCRIPT_DIR/install-gpui.sh" --retry-failed-package "$app" > "$TEST_ROOT/update.log"
    grep -Fxq -- --retry-failed-package "$TEST_ROOT/update-flags"
    "$SCRIPT_DIR/install-gpui.sh" --rollback-agent > "$TEST_ROOT/update.log"
    grep -Fxq rollback "$TEST_ROOT/update-actions"
    grep -Fxq 'rolled_back fixture' "$TEST_ROOT/update.log"
    printf 'activating\n' > "$TEST_ROOT/update-mode"
    "$SCRIPT_DIR/install-gpui.sh" --rollback-agent --before-done > "$TEST_ROOT/update.log"
    grep -Fxq before-done "$TEST_ROOT/update-actions"
    printf 'done\n' > "$TEST_ROOT/update-mode"
    expect_failure "Transition rollback is refused after done" \
        "$SCRIPT_DIR/install-gpui.sh" --rollback-agent --before-done
}
install_script_updates_agent
