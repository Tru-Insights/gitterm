# GitTerm GPUI preview (TRU-275 / TRU-280 / TRU-283, parent TRU-274)

This macOS-only app opens a 1440×900 shell with explicit local workspaces and
live Git status. Local retained Markdown/HTML tabs and their coordinator live-check
list are documented in [LOCAL_CONTENT_CHECKS.md](LOCAL_CONTENT_CHECKS.md). Start with `gitterm-gpui --workspace <dir>` (repeatable), or
choose **Add folder…** in the sidebar. With no saved/seeded folders it shows an
empty state with Add folder. Names come from folder names; branches and the Git
pane's staged, unstaged and untracked lists, loading and errors come from the
shared core. Only the selected workspace is polled.

`--sample` explicitly opens the original demo catalog, synthetic chat and Git
status; it cannot be combined with `--workspace` and never loads/saves the local
folder list. Demo layouts live in the config directory's `sample/` subdirectory.
`--terminal` and `--chat <fixture.jsonl>` retain their standalone routes.
Terminal panes still launch `$SHELL` in `$HOME`: workspace cwd awaits TRU-291's
`TerminalLaunch`. The Files tree, task/browser actions and sample-mode chat are
still synthetic. Local mode creates a shell session, with no restored chat or
saved sessions and no remote connections.

GPUI uses only `GITTERM_GPUI_CONFIG_DIR` (absolute; default
`~/.config/gitterm-gpui`). It never imports or writes V6 workspaces/settings.
The shell acquires the preview root's lifetime lock before opening its writer,
seeding tasks, binding servers or starting children. Quit (including ⌘Q, menu
Quit, Dock Quit, logout and the last window closing) runs GPUI's main-thread entity shutdown first,
then the named writer, chat, host/reaper, status/review and terminal completion
barrier, releases the lifetime lock, and finally requests platform termination.
Startup errors also drain and release ownership, show a native GPUI error prompt
with the message and preview root, and exit non-zero after dismissal.
Browser shutdown closes tool admission, drains accepted requests, stops engine
sessions even if Chrome has already exited, then gracefully closes owned Chrome.
Each wait is bounded and reports its phase on a timeout; no process signalling
is added by this ownership barrier.

The desktop shutdown barrier is in memory. If a previous version left
`.gpui-shutdown-pending`, replacement startup checks each recorded launch's PID
and birth time. A matching live launch blocks startup. The agent still
checks the legacy marker before importing tasks.
Browser profile
ownership refuses startup only when Chrome's `SingletonLock` names a live process
whose executable is Chrome. Stale or broken singleton artifacts are left intact
for Chrome to handle; GitTerm never deletes them or kills their named processes.
The V6 state root is never locked or recovered by this shell.

The native platform quit callback runs the same synchronous shell barrier as
menu Quit, before AppKit exits the process. GPUI's 200 ms timeout on
`on_app_quit` futures does not limit that barrier. Periodic Work-notes probes
and pushes do not gate desktop quit; focus and dirty issue-title saves still
drain. Named phase durations are logged as `[gpui-shutdown]`. See
[STARTUP_SHUTDOWN_PERFORMANCE.md](STARTUP_SHUTDOWN_PERFORMANCE.md) for the
TRU-274 diagnosis and synthetic measurements.

Explicit folders are canonicalized, deduplicated and saved by atomic tempfile
rename to **`local-workspaces.json`**:

```json
{"version": 1, "folders": ["/absolute/local/repo", "/absolute/another/folder"]}
```

CLI folders append to that list; Add folder saves before changing the catalog.
Missing saved folders remain visible as non-repositories, matching the core
collector's existing failure semantics. Invalid JSON, versions, duplicate or
relative paths fail startup with a path-specific error; the file is preserved.
Picker/save errors appear in stderr and an on-screen banner. No active selection,
status snapshots, runtime IDs or sessions are stored in this file.

The repository root is the agent's workspace; `gpui/` is separately locked and
excluded from root workspace commands. GPUI and the agent depend on
`crates/gitterm-core`; GPUI enables its `runtime` feature. The GPUI lock delta
adds **eight packages**: `gitterm-core`, `git2` 0.19, `libgit2-sys`, `libssh2-sys`,
`libz-sys`, `openssl-probe` 0.1, `openssl-sys` and `vcpkg`. The OpenSSL probe
references are disambiguated from the existing 0.2 version. Existing package
versions are unchanged; Tokio was already present and gains the shell's direct
executor dependency. Root `Cargo.lock` and the dependency-check script were
unchanged by it. The separate Wry graphs remain mandatory (see below).

## Stage 1 local adapter (TRU-274)

`gitterm_gpui_shell::workspace_status::WorkspaceStatus::dispatch(Intent, Instant)`
resolves selection indices and workspace/root identities into `Command::Selection`
and addressed `Command::Status` values. It owns one core `SelectionState` and
one core `GitStatusState` per local workspace/root. `status_view` projects core
state into the same read-only facts used by the Git pane. Bar clicks and Ctrl+n
share `SelectIndex`; Git entry, maintenance, wake, context refresh and completions
all go through the core reducers. Selection alone does not force collection.

One application-level `WorkspaceOwner` retains that model, one multi-thread Tokio
runtime, one `StatusRuntime` and its sole result bridge. Completions update the
owner on the GPUI context and notify the shell/panes, including hidden panes.
Dock close/move/reopen does not own, cancel or recreate jobs. A single five-second
maintenance clock drives only the active root, respects loading, adaptive core
backoff and the hidden-Git 15-second minimum, and detects >300-second wake gaps.
`SchedulePoll` never creates another timer. Application quit closes/drains the
shared runner; local blocking Git retains the core's accounted teardown behavior.

Adapter tests replay the local cases that Iced's
`workspace_selection_traces`, `status_poll_visibility_and_reset_traces`,
`input_wake_and_enter_git_reset_traces` and completion/backoff fixtures pinned
(`src/baseline_tests.rs`, deleted with Iced in stage 2(c); see the
`iced-final-v6` tag). They assert exact core commands, addressed roots and all
core fields after replay. The headless shell test
`live_local_status_crosses_application_bridge_and_survives_closed_git_pane`
creates a temporary repository and separate config, adds/selects it, runs the
real runner/bridge, renders and checks the Git pane's staged/untracked facts,
then collects a later filesystem change through maintenance. It uses GPUI's test
platform, no native application window or OS input.

Stage 1 PR 6 verification on arm64 macOS (18 November 2026): GPUI formatting,
all-target Clippy and the dependency boundary check exited 0. The unfiltered
workspace tests exited 101 solely for the known terminal test
`find_shortcuts_edit_navigate_close_restore_focus_and_export_callback` (PTY gate
deadline); it is unchanged. Excluding that one test, **102 tests passed**, exit 0.
Root `test --workspace` (**1,406 passed**, 14 ignored), Clippy with `-D warnings`
and formatting exited 0. Checks used `scripts/cargo.sh`,
`CARGO_TARGET_DIR=/private/tmp/gt-target-s1pr6`, `CARGO_HOME=/private/tmp/gpui-mockup-cargo`
and `-j 4`; `nice` was denied. The real-status evidence is the headless pipeline
above. No GUI, native picker interaction, screen control, VoiceOver or visual
comparison was performed.

For an isolated manual launch (never use the V6 config directory):

```sh
CARGO_HOME=/private/tmp/gpui-mockup-cargo CARGO_TARGET_DIR=/private/tmp/gt-target-s1pr6 scripts/cargo.sh build --manifest-path gpui/Cargo.toml --workspace --locked -j 4
GITTERM_GPUI_CONFIG_DIR=/private/tmp/gitterm-gpui-local-preview /private/tmp/gt-target-s1pr6/debug/gitterm-gpui --workspace /absolute/temp/repo
```

## Toolchain and build

Use the installed **rustup stable toolchain, Rust 1.99 or newer**. This package's
`rust-version` enforces the minimum (the root package declares none). Do not use Homebrew Cargo:
even `rustup run stable cargo` can find Homebrew's `rustc` on PATH.
`scripts/cargo.sh` obtains the installed compiler path from rustup and prepends
that toolchain's binaries before invoking Cargo. It never installs or updates
toolchains. `rust-toolchain.toml` also selects stable for rustup proxies.

From the repository root:

```sh
CARGO_BUILD_JOBS=4 CARGO_TARGET_DIR=/private/tmp/gt-target-tru280 nice -n 19 scripts/bundle-gpui.sh
scripts/cargo.sh fmt --manifest-path gpui/Cargo.toml -- --check
CARGO_TARGET_DIR=/private/tmp/gt-target-tru280 nice -n 10 scripts/cargo.sh clippy --manifest-path gpui/Cargo.toml --locked -j 4 -- -D warnings
scripts/check-gpui-deps.sh
```

Omit `nice -n 10` when the environment does not permit priority changes.

The separate, ad-hoc-signed bundle is
`$CARGO_TARGET_DIR/GitTerm GPUI.app` (default: `gpui/target/GitTerm GPUI.app`),
with identifier `com.cree8.gitterm.gpui`. This is the macOS release bundle.
The pinned stack is gpui-component/gpui-kit 0.11.0 and gpui-pre 0.3.14.
Cargo tree may print repeated `(*)` references; compare distinct package versions,
as the dependency check does.

### Versioned package, install and rollback

Run the Stage 8 release check before installing. Pass a disposable build of
the pre-Stage 8 agent from `56625bff73dc319fbf6cf41a1bdd4b79a6c8fa2a`.
The check uses isolated state and scratch launchd labels. It prints a result
and log path for each gate and exits nonzero for a failure or skip.

```sh
scripts/check-stage8-release.sh /absolute/path/to/pre-stage8/gitterm-v6-agent
```

Stage 8 still has an offline Viewer release blocker. The Viewer retains the
file and marks it stale. Its Browser button can still dispatch while the
agent is unavailable, and the open file stays stale after the agent returns.
The release check exercises both behaviors.

Build, verify, and install from the repository root (macOS):

```sh
scripts/bundle.sh
scripts/verify-gpui-bundle.sh 'gpui/target/GitTerm GPUI.app'
scripts/install-gpui.sh 'gpui/target/GitTerm GPUI.app'
```

If `CARGO_TARGET_DIR` is set, pass its `GitTerm GPUI.app` to the last two
commands. The bundler keeps `--features stt`, uses four Cargo jobs at nice 19,
and verifies the finished ad-hoc signature, arm64 executable, icon, microphone
description and (when available) whisper symbols. A stripped/unavailable symbol
table is reported as unchecked STT; signature and other checks still apply.

`CFBundleShortVersionString` comes from the app package in `gpui/Cargo.toml`
(`0.1.0`). `CFBundleVersion` is `<short git SHA>[-dirty]+YYYYMMDDTHHMMSSZ`,
with the timestamp in UTC; `-dirty` includes tracked changes and untracked
files. The shell's native standard About panel uses these same Info.plist keys,
so the displayed version identifies the installed bundle without a separate
compiled version string. The packaging test covers clean and dirty stamps.

Quit GPUI before installation or rollback. The installer requests normal
Quit from the installed GPUI and refuses replacement if another GPUI copy
is running. It verifies the staged app and asks a running Iced GitTerm V6
to quit normally. If Iced stays open, the installer names the blocking PID
and exits. Finish quitting Iced and retry the same command.

After the GPUI bundle is verified in place, the installer rechecks that Iced
has exited. It retires verified legacy bundles directly in `~/Applications`,
`/Applications`, and the destination directory. The old app files are
preserved in a sibling `.retired` folder, with a suffix if needed. The
archived `RetiredContents` disables the bundle, and the installer then
attempts to remove its old Launch Services registration. Retirement warnings
allow installation and GPUI backup pruning to finish. Build copies and
desktop data stay in place. Stale Dock icons and aliases are cosmetic.
Remove any manually configured jobs that launch a standalone Iced executable.

The installer defaults to `~/Applications/GitTerm GPUI.app`, prints old and
new build versions, and keeps the last three archived bundles named
`GitTerm GPUI.prev-<version>.app`. Duplicate versions gain a UTC/PID suffix.
Only those GPUI backups are pruned. Final signature failure restores the old
app. Concurrent script installs are locked; after an interrupted/crashed script,
inspect `.gitterm-gpui-install.lock` and any staging/backup before removing the
stale lock. Do not launch GPUI while installation is in progress.

The installer also installs or updates the local agent. Install on one Mac
first. Proceed to the second after the first reports `done` for the same
package. Before opening the Stage 8 desktop, check that both agents advertise
`content_v1`, `artifacts_v1`, `logs_v1` and `image_stream_v1`.

- **Waiting for open work.** The new GPUI bundle is installed and the old
  agent keeps serving. A Stage 8 agent applies a waiting update by itself
  when open work ends. For the first transition from an older agent, run the
  installed bundle's update command after open work ends. A forced restart
  ends chats mid-turn or waiting for an answer, workers, runs, open
  delegations, terminals and Preview agents. The installer passes
  `--restart-agent` to this agent command when you request a restart.

  ```sh
  app="$HOME/Applications/GitTerm GPUI.app"
  "$app/Contents/MacOS/gitterm-v6-agent" update --package "$app" --restart-agent
  ```

  To apply the first transition once work has ended, omit `--restart-agent`.
- **Agent unavailable.** Settings shows **Start agent** for a stopped
  installation. A crash loop shows the last exit code and offers the agent
  log and rollback command. A token mismatch offers the repair command.
  An older agent offers the install command and the command that ends open
  terminals.
- **Agent update failed or rolled back.** The script exits nonzero and
  reports the agent result. The GPUI bundle is already installed. The
  guard restores the previous executable and plist when the candidate fails
  during startup. Use `--retry-failed-package` only for an explicit retry of
  that package.

To restore the agent after the first Stage 8 update has finished (`done`),
quit GitTerm and run the offline restore below. It puts back the pre-Stage 8
executable and LaunchAgent plist kept by that update. Use this pair only
until the next agent update, which replaces both retained files. After that,
your own pre-update backup is the only copy of the pre-Stage 8 pair.
If the restore is interrupted, rerun both blocks from the top. The retained
pair stays available throughout the restore.

```sh
agent_label=com.cree8.gitterm.v6.agent
agent_plist="$HOME/Library/LaunchAgents/$agent_label.plist"
```

```sh
(
    set -eu
    domain="gui/$(id -u)"
    agent="$HOME/.local/bin/gitterm-v6-agent"
    retained_plist="$HOME/.config/gitterm-v6-agent/.agent-update-retained.plist"
    test -x "$agent.prev"
    test -s "$retained_plist"
    /usr/bin/codesign --verify --strict "$agent.prev"
    for label in "$agent_label.update-guard" "$agent_label"; do
        job="$domain/$label"
        attempts=0
        while :; do
            if /bin/launchctl print "$job" >/dev/null 2>&1; then
                if [ "$attempts" -eq 0 ]; then /bin/launchctl bootout "$job"; fi
            elif [ "$?" -eq 113 ]; then
                break
            else
                echo "Could not inspect $job." >&2
                exit 1
            fi
            attempts=$((attempts + 1))
            if [ "$attempts" -eq 10 ]; then
                echo "$job is still loaded." >&2
                exit 1
            fi
            sleep 1
        done
    done
    cp -p "$agent.prev" "$agent.restore"
    mv -f "$agent.restore" "$agent"
    cp -p "$retained_plist" "$agent_plist.restore"
    mv -f "$agent_plist.restore" "$agent_plist"
    /bin/launchctl bootstrap "$domain" "$agent_plist"
)
```

The remaining update guard plist can load at the next login. The guard reads
the finalized receipt and exits without changing the restored installation.
You can run the installer again when you are ready to update.

This restores the executable and plist while keeping current saved data.
Restoring the saved data from your backup also discards work saved after that
backup, including workspace edits, new tasks, and changes to saved chats.

During the first transition, use the Stage 8 installer's guarded rollback
while the receipt is activating or starting:

```sh
scripts/install-gpui.sh --rollback-agent --before-done
```

After a later update, the regular rollback requires a verified retained
pair that supports the active stores:

```sh
scripts/install-gpui.sh --rollback-agent
```

To restore the desktop bundle, run:

```sh
scripts/install-gpui.sh --rollback
```

Rollback restores the most recently archived backup (archive time, not build
time), verifies it, and archives the displaced app so it can be restored too.
Rollback also accepts the original signed `0.0.0` bundle archived during the
first versioned installation; it checks the GPUI identity and signature without
applying the new-package verifier's placeholder-version rejection.
An absolute `GITTERM_GPUI_INSTALL_DIR` overrides the destination for either
operation. Use a scratch `HOME` and install prefix for trials. An alternate
home limits app retirement to that prefix.
`nice -n 19 bash tests/gpui-bundle-scripts.sh` exercises installation, a second
installation, retention, rollback, running refusal, failure recovery, package
validation and version stamping entirely in temporary directories with fake
apps/platform checks, plus a tiny ad-hoc-signed arm64 fixture for the real
macOS verification tools. No app is launched and no GPUI release is compiled.

With the updated agent started and the previous GPUI closed, pass `--launch`
before the app path to open the installed bundle. The installer waits up to
60 seconds for the active task handoff receipt before opening a bundle that
uses agent-owned tasks. Legacy workers can delay the receipt until they exit.

### Recover agent tasks after restoring a copied state root

Stop both GPUI and the agent, and keep a copy of both state directories.
Restore the matching cutover fence and receipt alongside the task store. If
the receipt names a legacy task archive, restore that archive from the same
handoff. Keep `tasks.json` in the agent root. The agent saves the five most
recent pre-start snapshots there as `tasks-*.json.bak`.

Use the same desktop and agent config roots as the next launch. Set
`GITTERM_V6_CONFIG_DIR` and `GITTERM_V6_AGENT_CONFIG_DIR` for nondefault roots.

```sh
gitterm-v6-agent recover-task-store --rebind-copied-roots
```

The command verifies the active handoff, checks for live workers, and backs
up the selected agent task store before updating the recorded root identities.
Restart the agent, then open GPUI once the agent reports ownership.

## Stage 2 shell (TRU-280 / TRU-283)

`gitterm-gpui-shell::data::ShellData` is the read-only port for workspace,
session, status and file facts. `LocalData` reads the application owner on the
GPUI context; `SampleData` implements demo mode. GPUI does not depend on the
root package.
The stage 1 design is in the planning repository's
`docs/gpui-stage1-core-design.md` sections 1–2: dock entities do not own service
jobs or recreate sessions.

Every workspace retains its own dock and entity map. Session IDs and persisted
pane IDs are independent of dock positions. The panel registry resolves layout
IDs to these existing entities. Drag pane tabs to move, split or group them;
drag dividers to resize. More → Show pane reopens a closed pane using the same
entity. Session tabs also reopen/reveal their pane. Terminal entities/processes
and output history, chat entities and scroll state, and expanded file
directories remain in the pane when hidden or moved, across
workspace switches and in-process layout reloads. These are in-process
identities; only layout persists on disk. Each session owns its content view;
the dock and layout registry only refer to it. Dock close hides a pane;
More → `Close <session title> permanently` removes the selected session for
this launch and releases its content view. Dropping a terminal uses the existing
backend cancel-on-drop API (including reader join and child reaping). A restart
recreates preview sessions; full saved-session restore is deferred.

Clicks focus the terminal or chat under the pointer. Only the focused terminal
receives typing. Chat Find (Cmd+F/G), plain/Markdown copy (Cmd+C / Cmd+Shift+C),
and code Copy stay scoped to their chat pane, including its find input and rich
text children. The standalone `--terminal` and `--chat <fixture>` routes remain
available.

Layouts save atomically on dock changes under `GITTERM_GPUI_CONFIG_DIR`
(absolute), defaulting to `~/.config/gitterm-gpui`. Local workspace filenames
use a stable hash of each canonical folder path, so adding or removing folders
does not move another workspace's layout. Sample layouts stay in the
`sample/` subdirectory. Older top-level `layout-N.json` files are ignored and
left untouched. Real V3–V6 config directories, their descendants and symlink
aliases are rejected. Panes that no longer exist are dropped while the
remaining layout stays saveable. Duplicate IDs, malformed geometry,
unsupported versions and corrupt JSON are reported with the full file path in
stderr and an on-screen banner. That workspace starts with the default layout
and refuses saves for the launch; repair or move the file before restarting.
Other workspace layouts can still save.

Mocha/Latte use `origin/v6`'s `src/theme.rs` palette and `src/config.rs` defaults
(13px UI, 14px terminal). Toggle the palette from More. Ctrl+1–9 selects a
workspace; Cmd+1–9 selects its session; Option+/ opens shortcut help. The More
menu and New task dialog follow the approved private mockup. All task/browser
actions are samples and create no processes, tasks, branches or worktrees.

From the repository root, build and launch manually with an isolated directory:

```sh
CARGO_TARGET_DIR=/private/tmp/gt-target-tru280 scripts/cargo.sh build --manifest-path gpui/Cargo.toml --release --workspace --locked -j 4
GITTERM_GPUI_CONFIG_DIR=/private/tmp/gitterm-gpui-tru280 /private/tmp/gt-target-tru280/release/gitterm-gpui
```

Headless verification (does not open an app or send OS input):

```sh
CARGO_TARGET_DIR=/private/tmp/gt-target-tru283 scripts/cargo.sh test --manifest-path gpui/Cargo.toml --workspace --locked -j 4
CARGO_TARGET_DIR=/private/tmp/gt-target-tru283 scripts/cargo.sh clippy --manifest-path gpui/Cargo.toml --workspace --locked --all-targets -j 4 -- -D warnings
scripts/cargo.sh fmt --manifest-path gpui/Cargo.toml --all -- --check
scripts/check-gpui-deps.sh
```

The test feature is enabled directly on `gpui-pre` and `gpui-component`, following
the mockup. Enabling `gpui-kit/test-support` instead pulls conflicting optional
`gpui-fast-web` resolution constraints into this pinned graph. The added GPUI
lockfile entries are the shell and headless test dependencies; the root lockfile
stays untouched. TRU-283 integrates the content views without changing the
terminal crate. The chat crate exports its scoped key-binding initializer and
scroll state, and focuses itself when its background is clicked.

For TRU-280 on 18 November 2026, the GPUI workspace release build, Clippy with
`-D warnings`, formatting, tests (7 passed) and dependency check above all
exited 0 on arm64 macOS. Builds used `-j 4`; `nice` was denied. Root `Cargo.lock`
remained unchanged.

TRU-283 verification on arm64 macOS, rebased onto `origin/v6` at `282d0f3`
(including TRU-282): workspace debug build, formatting, all-target Clippy with
`-D warnings`, workspace tests (**86 passed**: 12 chat, 9 shell, 65 terminal),
and the dependency boundary check all exited **0**. Commands used
`CARGO_TARGET_DIR=/private/tmp/gt-target-tru283`, `-j 4`, and the existing
`CARGO_HOME=/private/tmp/gpui-mockup-cargo`; `nice` was denied and omitted.
The root lockfile and terminal crate have no task diff. New headless coverage
checks terminal/chat entity survival and history/scroll retention through dock
moves, grouping, collapse/reopen, workspace switching and layout reload;
permanent session close releases the terminal; two terminals and embedded chat
route click focus and typing independently. A two-chat test exercises Find,
plain/Markdown copy, and actual code Copy button clicks without cross-pane focus.
Shell tests start clean zsh fixtures without host rc/session-restore scripts.

Visual, VoiceOver, keyboard/IME and interactive docking feel-tests remain manual
acceptance; headless tests cover entity lifetime, layout persistence and
per-pane input.
No GUI was launched or driven for stage 2 verification.

## Wry finding: resolution, linking, and runtime are separate gates

**The untouched published manifests cannot share a Cargo workspace lockfile.**
Cargo resolves dependencies for all target platforms, even for a macOS build.
wry 0.48.1 requests Android-only `kuchikiki ^0.8` (stable 0.8.2), while
lb-wry 0.53.3 pins Android-only `kuchikiki =0.8.8-speedreader`.
Cargo refuses this same-compatible-version selection. Separate executable
members and macOS target dependency sections do not avoid that conflict.

A temporary resolver experiment succeeded after changing only lb-wry's
Android manifest dependency to `kuchikiki ^0.8`; its macOS source was unchanged.
That experiment was used only to test linking and registration. It is not
part of this repository: neither app uses a patched or vendored lb-wry.
The chosen package layout uses separate workspaces and lockfiles.

**After that manifest-only correction, both libraries link into one macOS
executable, but cannot initialize together.** The headless native probe in
`probes/wry-registration.rs` calls the real public `WryWebView::class()` from
each crate through its corresponding objc2 trait. This triggers the same lazy
Objective-C class registration used by WebView construction, without creating
a window, browser, NSApplication, or synthetic input.

Executed on arm64 macOS with Rust 1.99.1:

| Probe mode (fresh process) | Exit | Result |
| --- | --- | --- |
| wry 0.48 only | 0 | Registers `WryWebView` |
| lb-wry 0.53 only | 0 | Registers `WryWebView` |
| old then new | 101 | Second registration panics: class already exists |
| new then old | 101 | Second registration panics: class already exists |

The probe release link exited 0. wry uses objc2 0.5's `declare_class!` and
lb-wry uses objc2 0.6's `define_class!`; both explicitly name `WryWebView`.
Their ivars differ (`HashMap` versus `Mutex<HashMap>`), so reusing the first
class is unsafe. Other delegate class names and dynamically named URL scheme
handlers also overlap. Renaming one class alone is insufficient.

**Package rule: one Wry implementation per executable/process.** Keep Iced
and GPUI in separate binaries, app bundles, and Cargo workspaces.
A runtime backend switch or separate dylibs does not solve the process-wide
Objective-C collision. Full WebView construction was unnecessary once class
registration failed, and no GUI was launched.

## Stage 0 verification (historical)

The preserved native probe release link exited 0; its four outcomes above
were executed on arm64 macOS, not inferred from source. The probe is retained
as source evidence only, outside Cargo targets: reproducing its combined
link requires the experimental manifest correction described above.

On arm64 macOS with rustup stable Rust 1.99.1, these checks exited 0:

- Iced build, test, Clippy (`-D warnings`), and formatting; build, test and
  Clippy also passed with `--features excalidraw`.
- Iced release build and bundle creation/signature verification via
  `scripts/bundle.sh` with `stt excalidraw`.
- GPUI release build, bundle creation/signature verification, formatting,
  and Clippy (`-D warnings`).
- Dependency boundary check and its regression cases; root `Cargo.lock`
  and the Windows workflow have no diff against `origin/v6`.

Iced tests reported 1,291 passes with default features and 1,303 with
Excalidraw, with 14 existing ignored tests in each run. Builds used `-j 4`
and separate temporary target directories. The environment denied `nice`,
so it was omitted. Neither app was launched; no CI run or visual check is
claimed. See the TRU-275 task handoff for commands and complete exit codes.

## Terminal route prototype (TRU-278)

`gitterm-gpui --terminal` opens an agent-owned `$SHELL` PTY and displays its
output through [`gitterm-terminal`](crates/terminal/README.md). In Preview, set
`GITTERM_V6_AGENT_CONFIG_DIR` to the configuration directory of a running
isolated agent.

Build/test/lint from this workspace now include that member by default; use
`fmt --manifest-path gpui/Cargo.toml --all -- --check` to include its sources.
All terminal fixtures use owned PTYs and GPUI's headless test platform.

## Native chat fixture viewer (TRU-281)

`gitterm-gpui --chat <fixture.jsonl>` opens the display-only native chat viewer
in the `gitterm-gpui-chat` workspace member. See
[`crates/chat/README.md`](crates/chat/README.md) for synthetic fixtures, the
harness event boundary, behavior parity, headless interaction tests and the
5,000-row performance budget. The root Iced dependency graph is unchanged.
