#!/bin/bash
# Stage GPUI before replacing it. Request normal Quit from installed runtimes.
set -euo pipefail
shopt -s nullglob
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
die() { echo "install-gpui: $*" >&2; exit 1; }
LAUNCH=false
RESTART_AGENT=false
RETRY_FAILED=false
while [ "$#" -gt 0 ]; do
    case "$1" in
        --launch) LAUNCH=true ;;
        --restart-agent) RESTART_AGENT=true ;;
        --retry-failed-package) RETRY_FAILED=true ;;
        *) break ;;
    esac
    shift
done
BEFORE_DONE=false
if [ "$#" -eq 2 ] && [ "$1" = --rollback-agent ] && [ "$2" = --before-done ]; then
    BEFORE_DONE=true
    set -- --rollback-agent
fi
[ "$#" -eq 1 ] || die "Usage: $0 [--launch] [--restart-agent] [--retry-failed-package] <built .app> | --rollback | --rollback-agent [--before-done]"
DESKTOP_ROOT=${GITTERM_V6_CONFIG_DIR:-"$HOME/.config/gitterm-v6"}
AGENT_ROOT=${GITTERM_V6_AGENT_CONFIG_DIR:-"$HOME/.config/gitterm-v6-agent"}
INSTALL_DIR=${GITTERM_GPUI_INSTALL_DIR:-"$HOME/Applications"}
[[ "$INSTALL_DIR" = /* ]] || die "Install directory must be absolute: $INSTALL_DIR"
mkdir -p "$INSTALL_DIR"
INSTALL_DIR=$(cd "$INSTALL_DIR" && pwd -P)
CURRENT="$INSTALL_DIR/GitTerm GPUI.app"
if [ "$1" = --rollback-agent ]; then
    agent="$CURRENT/Contents/MacOS/gitterm-v6-agent"
    [ -x "$agent" ] || die "The installed app has no agent rollback command"
    if [ "$BEFORE_DONE" = true ]; then
        exec "$agent" rollback-installed --before-done
    fi
    exec "$agent" rollback-installed
fi
LOCK="$INSTALL_DIR/.gitterm-gpui-install.lock"
mkdir "$LOCK" 2>/dev/null || die "Another install is active (or inspect stale lock): $LOCK"
STAGE=
ARCHIVE=
REPLACED=false
COMMITTED=false
cleanup() {
    local result=$?
    trap - EXIT
    if [ "$COMMITTED" = false ] && [ -n "$ARCHIVE" ]; then
        if [ "$REPLACED" = true ]; then rm -rf -- "$CURRENT"; fi
        if ! mv -- "$ARCHIVE" "$CURRENT"; then
            echo "Recovery failed; previous app remains at $ARCHIVE" >&2
            result=1
        fi
    elif [ "$COMMITTED" = false ] && [ "$REPLACED" = true ]; then
        rm -rf -- "$CURRENT"
    fi
    if [ -n "$STAGE" ]; then rm -rf -- "$STAGE"; fi
    rmdir "$LOCK"
    exit "$result"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
gpui_processes() {
    local processes
    processes=$(ps -axww -o comm=) || die "Cannot inspect running processes; refusing replacement"
    # comm includes the executable path and excludes argv.
    printf '%s\n' "$processes" | grep -E '(^|[[:space:]]|/)gitterm-gpui$|GitTerm GPUI[^/]*\.app/Contents/MacOS/' || true
}
quit_installed_gpui() {
    local processes installed="$CURRENT/Contents/MacOS/gitterm-gpui"
    processes=$(gpui_processes) || exit 1
    [ -n "$processes" ] || return 0
    [ "$processes" = "$installed" ] || die "GitTerm GPUI is running outside this installation; quit it before installing or rolling back"
    /usr/bin/osascript - "$CURRENT" <<'APPLESCRIPT' || die "Could not request normal Quit from GitTerm GPUI"
on run arguments
    set installedApp to item 1 of arguments
    if application installedApp is running then
        tell application installedApp to quit
    end if
end run
APPLESCRIPT
    local deadline=$((SECONDS + 20))
    while [ "$SECONDS" -lt "$deadline" ]; do
        processes=$(gpui_processes) || exit 1
        [ -n "$processes" ] || return 0
        [ "$processes" = "$installed" ] || die "GitTerm GPUI is running outside this installation; refusing replacement"
        sleep 0.25
    done
    die "GitTerm GPUI is running; finish its normal Quit before replacing the bundle"
}
version() {
    /usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$1/Contents/Info.plist"
}
backups() {
    BACKUPS=("$INSTALL_DIR"/GitTerm\ GPUI.prev-*.app)
    local app name sorted
    [ "${#BACKUPS[@]}" -gt 0 ] || return 0
    for app in "${BACKUPS[@]}"; do
        [ -d "$app" ] && [ ! -L "$app" ] || die "Refusing invalid backup: $app"
        name=${app##*/}
        [[ "$name" =~ ^GitTerm\ GPUI.prev-[a-zA-Z0-9._+-]+\.app$ ]] || die "Invalid backup name: $app"
    done
    # macOS ls compares subsecond mtimes; Bash 3.2's -nt/-ot only use seconds.
    sorted=$(ls -1dt -- "${BACKUPS[@]}") || die "Cannot order GPUI backups"
    BACKUPS=()
    while IFS= read -r app; do BACKUPS[${#BACKUPS[@]}]=$app; done <<< "$sorted"
}
backups
ROLLBACK=
if [ "$1" = --rollback ]; then
    [ "${#BACKUPS[@]}" -gt 0 ] || die "No previous GPUI bundle in $INSTALL_DIR"
    SOURCE=${BACKUPS[0]}
    ROLLBACK=$SOURCE
else
    [ -d "$1" ] || die "Bundle not found: $1"
    SOURCE=$(cd "$1" && pwd -P)
fi
verify_candidate() {
    local plist="$1/Contents/Info.plist"
    local fence="$DESKTOP_ROOT/.agent-task-cutover"
    if [ -e "$fence" ] || [ -L "$fence" ]; then
        local task_store_version
        task_store_version=$(/usr/libexec/PlistBuddy -c 'Print :GitTermAgentTaskStoreVersion' "$plist" 2>/dev/null) || task_store_version=
        [ "$task_store_version" = 1 ] || die "The agent owns this installation's task store. Install a GPUI bundle that supports it."
    fi
    if [ -n "$ROLLBACK" ]; then
        "$SCRIPT_DIR/verify-gpui-bundle.sh" --rollback "$1"
    else
        "$SCRIPT_DIR/verify-gpui-bundle.sh" "$1"
    fi
}
verify_candidate "$SOURCE"
NEW_VERSION=$(version "$SOURCE")
OLD_VERSION=none
HAD_CURRENT=false
if [ -e "$CURRENT" ] || [ -L "$CURRENT" ]; then
    [ -d "$CURRENT" ] && [ ! -L "$CURRENT" ] || die "Refusing invalid installed app: $CURRENT"
    OLD_VERSION=$(version "$CURRENT")
    [[ "$OLD_VERSION" =~ ^[a-zA-Z0-9][a-zA-Z0-9._+-]*$ ]] || die "Unsafe installed version: $OLD_VERSION"
    HAD_CURRENT=true
fi
STAGE=$(mktemp -d "$INSTALL_DIR/.gitterm-gpui-stage.XXXXXX")
ditto "$SOURCE" "$STAGE/GitTerm GPUI.app"
verify_candidate "$STAGE/GitTerm GPUI.app"
quit_installed_gpui
if [ -z "$ROLLBACK" ]; then
    "$STAGE/GitTerm GPUI.app/Contents/MacOS/gitterm-v6-agent" quit-iced-for-install
fi
processes=$(gpui_processes)
[ -z "$processes" ] || die "GitTerm GPUI is running; refusing replacement"
if [ "$HAD_CURRENT" = true ]; then
    DEST="$INSTALL_DIR/GitTerm GPUI.prev-$OLD_VERSION.app"
    # Reinstalling the same version must never overwrite an existing backup.
    if [ -e "$DEST" ] || [ -L "$DEST" ]; then
        DEST="$INSTALL_DIR/GitTerm GPUI.prev-$OLD_VERSION-$(date -u +%Y%m%dT%H%M%SZ)-$$.app"
    fi
    [ ! -e "$DEST" ] && [ ! -L "$DEST" ] || die "Backup already exists: $DEST"
    mv -- "$CURRENT" "$DEST"
    ARCHIVE=$DEST
    # Order by time archived, not by a bundle's original build/copy mtime.
    touch "$ARCHIVE"
fi
mv -- "$STAGE/GitTerm GPUI.app" "$CURRENT"
REPLACED=true
codesign --verify --deep --strict "$CURRENT"
COMMITTED=true
if [ -n "$ROLLBACK" ]; then
    rm -rf -- "$ROLLBACK"
else
    "$CURRENT/Contents/MacOS/gitterm-v6-agent" retire-iced-launches "$INSTALL_DIR" ||
        echo "install-gpui: Warning: could not complete GitTerm V6 retirement" >&2
fi
backups
while [ "${#BACKUPS[@]}" -gt 3 ]; do
    OLDEST=${BACKUPS[${#BACKUPS[@]}-1]}
    rm -rf -- "$OLDEST"
    backups
done
echo "GitTerm GPUI: $OLD_VERSION -> $NEW_VERSION"
echo "Installed at: $CURRENT"

AGENT_PENDING=false
if [ -z "$ROLLBACK" ]; then
    agent="$CURRENT/Contents/MacOS/gitterm-v6-agent"
    set -- update --package "$CURRENT"
    [ "$RESTART_AGENT" = false ] || set -- "$@" --restart-agent
    [ "$RETRY_FAILED" = false ] || set -- "$@" --retry-failed-package
    if "$agent" "$@"; then
        :
    else
        agent_status=$?
        if [ "$agent_status" -eq 3 ]; then
            echo "GitTerm GPUI installed successfully. The agent update still needs a restart." >&2
            AGENT_PENDING=true
        else
            echo "GitTerm GPUI installed successfully. The agent update failed." >&2
            exit 1
        fi
    fi
fi

if [ "$LAUNCH" = true ]; then
    task_store_version=$(/usr/libexec/PlistBuddy -c 'Print :GitTermAgentTaskStoreVersion' "$CURRENT/Contents/Info.plist" 2>/dev/null) || task_store_version=
    if [ "$task_store_version" = 1 ]; then
        receipt="$AGENT_ROOT/.task-store-handoff.json"
        deadline=$((SECONDS + 60))
        until [ -f "$DESKTOP_ROOT/.agent-task-cutover" ] &&
            [ "$(/usr/bin/plutil -extract version raw -expect integer "$receipt" 2>/dev/null)" = 1 ] &&
            [ "$(/usr/bin/plutil -extract active raw -expect bool "$receipt" 2>/dev/null)" = true ]; do
            [ "$SECONDS" -lt "$deadline" ] ||
                die "Installed GPUI, but the agent task receipt is inactive. Check the running agent and any legacy workers before launching GPUI."
            sleep 1
        done
    fi
    open "$CURRENT"
fi
[ "$AGENT_PENDING" = false ] || exit 3
