# TRU-150 · Stage 8 implementation: content, helper processes and agent lifecycle

**Implementation plan, revision 1 (plan only).**

The source of record is Stage 8 of the agent-only master plan
(`AGENT-ONLY-master-plan.md` at `dcf7b315`), with its Principal model, Store
handoff and Done checklist. This plan also builds on:

- the Stage 2(c) plan (Iced runtime deleted; `iced_retirement.rs`,
  `desktop_install.rs`, `install-gpui.sh` and ICED-RETIRE-SCOPE stay);
- the Stage 5 plan in this tree (WORKER-SURVIVES-RESTART: a restart
  interrupts workers; Resume is explicit);
- the Stage 6 plan (`ea0c76ae`): subsystem readiness, the isolated Preview
  agent (slice 4, O5), recordings moved with the browser profile (O2), and
  the log server handed to Stage 8 (§1.7);
- the Stage 7 plan (`946a2417`): `Hosts.Watch` for remote host health,
  `Repo` feeds, and Files/folder-picker reads handed to Stage 8 (§1.6);
- the owner decisions AGENT-ONLY, AGENT-OWNS-ALL, ICED-RETIRE-SCOPE,
  TERMINALS-AGENT-RESTART, WORKER-SURVIVES-RESTART, CATALOG-PRINCIPALS,
  MACS-EDIT-EACH-OTHER and STAGE3-CUTOVER-NOTES in `docs/agent-only.md`.

This plan does not restate those documents.

**Line references** are pinned to `fa653174`, the Stage 5 branch head. It
contains `origin/v6` at `3a4208fc`, 1(b) round 5 and Stage 5. It does not
contain 1(d), 2(c), 3, 4, 6 or 7. Slice 0 re-pins every reference on `v6`
once those are merged.

**When implementation can start.** Stages 2, 5, 6 and 7 are on `v6` (the
master plan's list), and with them 1(a–d), 3 and 4. Slices 1–4 are additive
agent work and can start once Stage 6 is on `v6`. Slice 5 (the GPUI cutover)
needs Stage 7, because it reuses `Repo` invalidations for viewer reloads and
`Hosts.Watch` for remote health.

**The OS service activation stays available while the agent is down.** It is
the one client-side lifecycle action this plan keeps (§3.3, decision D1).

## 1. Inventory (done is measured against this list)

`S/` is `gpui/crates/shell/src/`, `CH/` is `gpui/crates/chat/src/`, `G/` is
`gpui/src/`, `C/` is `crates/gitterm-core/src/`, `A/` is `src/agentd/`,
`BIN/` is `src/bin/gitterm-agent/`.

A row is done when its GPUI code is deleted or re-pointed to the agent
endpoint named in §2, with the slice's test, and the slice 6 guard fails if
the code comes back.

### 1.1 Localhost content and health servers

| ID | Where | Process | Today | Destination |
|---|---|---|---|---|
| L1 | `S/task_host.rs:786-826` (bind before publishing the host; production uses `log_server::start_server` on the V6 band, others `LoopbackEphemeral`), `:359` (`Servers.log`), `:1249-1251` (`log_state`), `:2353-2389` (shutdown) | GPUI, every Live and Preview launch | Unauthenticated loopback HTTP on ports 33030–34029 (`C/log_server.rs:11-12,72-91,127-157`) | Deleted. Terminal logs come from the agent (§2.4) |
| L2 | `C/log_server.rs:94-124` routes `/`, `/tab/{id}`, `/file/{id}`, plus `C/plans.rs` document routes | core, run by GPUI | `/file/{id}` has no GPUI writer. Plans/docs routes have no GPUI reader: the GPUI plans viewer reads files natively | `/` and `/tab` move to the agent log route. `/file` and the plans routes are dropped (D6) |
| L3 | `S/view_preferences.rs:145-163` (`toggle_log_mirroring`, saves `terminal_log_mirroring_enabled`), `:166-271` (`sync_log_mirroring`) | GPUI | When **Mirror:on** (`S/bottom_panel.rs:180-186`), exports every main terminal in every workspace, hidden ones included, every 15 s (`:271`) into L1's memory | Deleted. The setting becomes a `HostSettings` field the agent reads (Stage 4 owns settings). No export loop |
| L4 | `S/lib.rs:1364-1380` | GPUI | Pushes the active workspace's `plans_dir`/`docs_dir` into L1 on every visibility pass | Deleted with L1 |
| L5 | `S/task_host.rs:727,748` | GPUI | Task and browser MCP are `None` in shipped builds (`cfg(not(test))`). Test hosts still bind | 1(b) and Stage 6 slice 7 own these. Slice 0 confirms they are gone |

### 1.2 Client artifact writes and temp files

| ID | Where | Process | Today | Destination |
|---|---|---|---|---|
| W1 | `S/content/actions.rs:81-87` (`browser_out_dir` = `$TMPDIR`), `:94-123` (`browser_page` writes `gitterm-gpui-<stem>_{preview,file}.html`, `:120-121`) | GPUI | **Open in browser** for a local file writes a rendered page to `$TMPDIR`, never removed | `CreateArtifact` (§2.3). The agent writes it under its root and sweeps it |
| W2 | `S/content/actions.rs:225-267` (`open_viewer_in_browser`; remote HTML to a kept `tempfile`, `:239-252`) | GPUI | Same, for remote content | `CreateArtifact` from the bytes the viewer already holds |
| W3 | `CH/view/attachments.rs:35-66` (`Scratch` 0700 dir in `$TMPDIR`), `:82-92` (`/usr/bin/base64 -D`), `:225-265` (`/usr/bin/sips` resize/re-encode, then `base64`) | GPUI | Composer and sent-image thumbnails go through temp files and three helper processes | `PrepareImage` (§2.3, D8). Thumbnails decode in-process with the `base64` crate GPUI already uses (`S/content/mod.rs:71-76`) |
| W4 | `G/stderr_log.rs:4-6,28-62` | GPUI | Redirects GPUI's own stderr to `<desktop root>/gpui.stderr.log`, rotated at 20 MB at start | **Owner decision D9.** Recommended: keep as the one allowlisted client diagnostic file |
| W5 | Viewed marks (`S/content/session.rs:563-574`) | GPUI | Review viewed-marks writer | **Stage 4** (master: host-scoped review marks). Slice 0 confirms |

### 1.3 Editor, URL and command launches

| ID | Where | Process | Today | Destination |
|---|---|---|---|---|
| E1 | `S/content/actions.rs:170-191` → `C/editor.rs:82-110` (`launch_command`, `tokio::process::Command::new(program)`) | GPUI | **Open in editor** spawns the configured editor (`work_sidebar.rs:1801,1933`, `content/session.rs:998`). Local workspaces only (`actions.rs:135`) | `OpenInEditor` (§2.3), run by the agent from `HostSettings.editor` |
| E2 | `S/content/actions.rs:146-169` (`OpenEditor::terminal` → `new_terminal_launch` with `$EDITOR` command), `:194-216` (`edit_selected_file`) | GPUI | Editor-in-terminal in a new pane | **1(d)**: the pane is an agent PTY. Slice 0 confirms; Stage 8 adds only the guard |
| E3 | `S/content/actions.rs:48-71` (`open_file` → `cx.open_url(file://…)`); `cx.open_url` at `S/work_sidebar.rs:1063`, `S/lib.rs:4476`, `S/terminal_setup.rs:73`, `S/content/window.rs:180,501`, `S/content/session.rs:397` | GPUI | Platform opener on a click | **Stays in the client** (presentation). Only the URL's source changes (W1/W2) |
| E4 | `G/macos.rs:30-39` | GPUI dev terminal window | Spawns `/usr/bin/open -- <url>` from a background thread | `cx.open_url` (no spawn) |
| E5 | `S/chat/preview_agent.rs:162-173` (`serve --preview-claude` child), and Stage 6 slice 4's planned Preview child agent | GPUI Preview | GPUI spawns and supervises agent children | The local agent supervises Preview children (D11, §3.6) |
| E6 | `S/chat/provider.rs:295,738`, `S/workspace_navigation.rs:304-334` (Pi), `gpui/crates/terminal/src/pty.rs:62` | GPUI | App-hosted providers and PTYs | **1(a–d)** delete them. Stage 8's guard fails on them (§5.6) |
| E7 | `S/task_host_runs.rs:875` (`git`) | GPUI task host | Delegation guard git | **1(b)** deletes the GPUI task host |

### 1.4 Log and recording maintenance

| ID | Where | Process | Today | Destination |
|---|---|---|---|---|
| M1 | `S/chat/background.rs:10` (`SNAPSHOT_SWEEP` = 1 h), `:16-50` (`snapshot_job`), `:77,120-130,200-215` (sweep at start, hourly, at chat close); `S/chat.rs:2297-2350` (maintenance queue); retention `C/turn_snapshots.rs:16` (14 days) | GPUI, every instance | Deletes expired turn snapshots in `<desktop root>/turn-snapshots` and `$TMPDIR`. The agent writes snapshots for its own chats (`A/local_host/acp.rs:514,666`) | Agent maintenance job (§2.4, D10) |
| M2 | `BIN/install.rs:139-147` (`StandardOutPath`/`StandardErrorPath` = `agent.{stdout,stderr}.log`) | launchd, agent | Never rotated | Agent rotation (§2.4) |
| M3 | Browser recordings (`recordings/`) | agent (Stage 6 moves them) | No retention anywhere in v6 | **Skipped.** v6 has no recording retention and nobody asked for one |
| M4 | GPUI stderr log rotation (`G/stderr_log.rs:65-90`) | GPUI | Rotation at start | Follows W4 |

### 1.5 Agent lifecycle in GPUI

`S/agent_lifecycle.rs` is mounted as `local_agent::lifecycle` (`S/local_agent.rs:2-3`).

| ID | Where | Today | Destination |
|---|---|---|---|
| G1 | `S/task_host.rs:1019-1029` | Starts the loop for Live, non-Safe-Mode, default-root launches (`manages_root`, `agent_lifecycle.rs:371-375`) | Replaced by one `Lifecycle.Watch` subscription per installation (§3.2) |
| G2 | `agent_lifecycle.rs:376-445` | Every 5 s (`:432-443`, 20 × 250 ms) on a background thread: builds a `System` (`:397-406`) and runs `check` | Deleted |
| G3 | `agent_lifecycle.rs:77-145` (`probe`) | Stats the token file (`:80`), builds a new Tokio runtime per probe (`:89-92`), connects, runs `Handshake` (whose `task_activity` takes the executor mutex and walks **every delegation** in the store, `A/task_host.rs:458-475`) and `ListClaudeChats` (every registered chat plus all closed session UIDs, `A/server.rs:1649-1670`) | Agent counters (§3.2). No enumeration on an idle check |
| G4 | `agent_lifecycle.rs:147-161` (`bundled_version`) | Spawns `<bundle>/gitterm-v6-agent --version` on **every** cycle while the agent runs (`check`, `:296`): about 12 process spawns a minute | The client compares its own build version with the agent's `Handshake.agent_version`. No spawn |
| G5 | `agent_lifecycle.rs:169-185` (`install_binary`), `:324-345` | Runs the bundled `gitterm-v6-agent install` on click, or automatically after two idle checks when the agent is older | Agent self-update (§3.4) or the installer (§3.1) |
| G6 | `agent_lifecycle.rs:196-232` (`start_installed`) | `/bin/launchctl print`, `bootstrap`, `kickstart` | Kept as the one allowlisted OS-activation call (D1) |
| G7 | `agent_lifecycle.rs:238-261` (`version_key`, `older_than`) | Version ordering, never downgrades | Moves to the agent's update check. The client keeps a copy for the "agent older than this app" comparison |
| G8 | `agent_lifecycle.rs:349-370,447-487` (`request`, `panel`) | Status and one action button in Settings and the startup offer; hidden in Preview and Safe Mode | Kept as the presentation of §3.3 |

### 1.6 Agent-side lifecycle today

| ID | Where | Today |
|---|---|---|
| X1 | `BIN/main.rs:56-70`, `BIN/install.rs:35-185` | `install` copies itself to `~/.local/bin/gitterm-v6-agent` (keeping `.prev`, `:114-120`), writes the token (`:112`, 0600), `config.json` (`:113`), the LaunchAgent plist (`KeepAlive`, `RunAtLoad`, launchd PATH, `:123-150`), then `bootout` and `bootstrap` with bounded retries (`:154-184`). Then retires installed Iced (`desktop_install.rs`) |
| X2 | `scripts/install-gpui.sh` | Owner-run. Stages and verifies the GPUI bundle, asks Iced to quit (`:96`), replaces the bundle keeping three `.prev` backups, retires Iced (`:118`). On the Stage 3 branch it also asks the installed GPUI to quit (STAGE3-CUTOVER-NOTES 4). **It does not install or update the agent** |
| X3 | `scripts/bundle-gpui.sh:61` | Ad-hoc signature (`codesign -s -`). There is no Developer ID |
| X4 | `A/server.rs:899-975` (`Handshake`), `A/server.rs:1000-1075,2317-2360` (`ListDir`, `ReadFile`) | Version, protocol, capabilities and task activity. File reads use canonical containment under a caller-supplied root. Stage 3 adds catalog admission only for the legacy absolute-path workspace shape |

**Lifecycle metadata to import.** None found: GPUI keeps lifecycle state in
memory (`agent_lifecycle.rs:45-51`). Slice 0 re-checks the merged `v6`
settings and desktop root for any lifecycle field. Anything found is imported
once into the agent's `config.json` by the installer.

### 1.7 Assigned to other stages (checked by the Stage 8 guard)

- Viewer, Files and folder-picker **directory reads and file content**:
  Stage 8 (this plan, §2.2), as Stage 7 §1.6 assigned.
- Review reads of turn snapshots (`S/content/session.rs:578-584`): Stage 7
  `Repo.Review`. Slice 0 confirms they moved. If they did not, slice 5 moves
  them onto `ReadFile` with the snapshot root.
- Speech-to-text model files and inference: Stage 9.

## 2. Agent endpoints

### 2.1 Rules for every Stage 8 contract

- **Additive.** New fields and RPCs in `proto/gitterm/agent/v6/agent.proto`.
  No existing field, number or RPC changes meaning.
- **Capabilities**, each advertised only when served: `content_v1`,
  `artifacts_v1`, `logs_v1`, `lifecycle_v1`. Clients send
  `gitterm-stage8: v1`, following the Stage 7 pattern.
- **Request IDs.** Every mutation (`CreateArtifact`, `OpenInEditor`,
  `RequestUpdate`, `CancelUpdate`) carries a principal-scoped `request_id`.
  A retry with the same ID returns the original receipt, including after a
  reconnect. The receipt table is in memory, capped at 256 entries, except
  the update receipt (§3.4), which is a file.
- **Off the executor.** File I/O, rendering, image preparation and process
  spawns run on blocking workers. No lock is held across I/O.
- **Cancellation.** Dropping a stream stops the read at the next chunk. A
  cancelled `PrepareImage` or `CreateArtifact` deletes its partial output.

### 2.2 Content: reads with path grants

The existing `ListDir` and `ReadFile` RPCs already stream with canonical
containment (`A/server.rs:1000-1075`), and remote workspaces already use them
(`S/remote_client.rs:298-319`). Stage 8 extends them instead of adding a
second read path:

- `ListDirRequest` and `ReadFileRequest` gain `workspace_uid`, `root_id` and
  `relative_path`. When `workspace_uid` is set, the agent resolves the
  workspace in its catalog and the root from the workspace's **grant set**,
  never from a caller-supplied path.
- The **grant set** of a workspace is: its directory, its granted repos and
  its live task checkouts (Stage 3 admission), its document roots
  (`workspace_config::document_roots`, today's plans and docs), and two
  named read-only roots that v6 previews: the shared guidelines file
  (`S/content/session.rs:774-780`) and the provider configuration roots the
  agent sidebar lists (`S/agent_sidebar.rs:376-385`).
- Containment: reject absolute, empty and `..` components before
  canonicalising, canonicalise, require the result inside the canonical
  root, then open and compare the opened file's `(dev, ino)` with the
  canonical path's metadata. This closes the swap race that a
  canonicalise-then-open check leaves.
- `ReadFileChunk` gains `signature` (size and mtime) on the first chunk, so
  the viewer can skip a reload whose content did not change. Reload triggers
  come from Stage 7 `Repo.WatchCheckout` deltas that name the path. Stage 8
  adds no watcher.
- `ListDocuments(workspace_uid)` returns `plans::list_documents` for the
  workspace's document roots. Documents are then read with `ReadFile`.
- The **folder picker** keeps today's shape: `ListDir` with an absolute root,
  directories only. That is what the remote picker already sends, and
  CATALOG-PRINCIPALS keeps it for the desktop shared bearer.
- The legacy request shapes keep working for old remote Macs. A Stage 8
  client sends the `workspace_uid` shape to hosts with `content_v1`, and the
  legacy shape to remote hosts without it. Both are served by an agent, so
  this is protocol compatibility, not a client fallback.

### 2.3 Artifacts, editor and image preparation

- **`CreateArtifact { request_id, html, name_hint }`** writes `html` (at
  most 16 MB) to `<agent root>/artifacts/` (directory 0700, file 0600,
  agent-chosen name `<random>-<sanitised hint>.html`) and returns its
  absolute path. The client hands `file://<path>` to `cx.open_url` on the
  user's click. One path serves local and remote content: the viewer already
  holds the rendered document (W1, W2). "Rendered content missing" opens the
  original file URL, as v6 does, after `ReadFile` admission confirmed the
  path is in the grant set.
- **Artifact sweep**, on each create and at agent start: delete artifacts
  older than 24 h, then the oldest beyond 200. No timer.
- **`OpenInEditor { request_id, workspace_uid, root_id, relative_path, line }`**
  resolves the path as §2.2, builds the command with
  `editor::build_open_command` from `HostSettings.editor`, spawns it as an
  agent child and reports a non-zero exit inside the existing report window
  (`C/editor.rs:82-110`). The agent runs in the user's GUI launchd domain, so
  GUI editors open in the user's session. The launchd environment is the
  plist's (`BIN/install.rs:135-138`); slice 3 tests `code`, `zed` and
  `open -a` under it.
- **`PrepareImage { request_id, media_type, bytes }`** (at most 30 MB in)
  runs today's `sips` pipeline in the agent, in a 0700 scratch directory
  under the agent root, and returns the prepared payload and its media type.
  `validate_images` runs on the result in the agent and again in the client
  before send.

### 2.4 Logs and maintenance

- **Terminal logs.** When `HostSettings.terminal_log_mirroring_enabled` is
  on, the agent binds one loopback HTTP listener on an OS-assigned port and
  serves `/<token>/` (index) and `/<token>/s/<session_uid>` (one session).
  `token` is 32 random bytes per agent start. Pages are rendered **on
  request** from agent PTY scrollback (1(d)), for main terminal sessions in
  catalog workspaces. Bottom terminals stay excluded, as in v6. Each session
  page is capped at its last 2 MB; the index lists names only. No export
  loop, no snapshot copy. Turning the setting off closes the listener.
- **`OpenTerminalLogs {}`** returns the capability URL. GPUI shows it as an
  **Open terminal logs** action beside the Mirror toggle.
- **Agent logs.** At start, and on the agent's single hourly maintenance
  tick, rename `agent.stdout.log`/`agent.stderr.log` to `.1` when over 20 MB
  and reopen file descriptors 1 and 2 onto fresh files (`dup2`), as
  `G/stderr_log.rs` does. Repeated identical error lines are collapsed to one
  line with a count per 60 s, so a failing loop cannot fill the disk.
- **Turn snapshots.** The same hourly tick, plus a chat-close hook, runs
  `turn_snapshots::maintain_cancellable` once per host for the agent's
  catalog workspaces. It runs whether or not any client is open. Location:
  D10.
- **Show agent log** in the lifecycle panel hands `file://<agent root>/agent.stderr.log`
  to the platform opener. That works while the agent is down, which is when
  it is needed. GPUI never reads the file.

### 2.5 Lifecycle

- **`Lifecycle.Watch {}`** streams a snapshot, then a whole new snapshot on
  every change (it is small, under 1 KB):
  `{agent_version, protocol, capabilities, root, endpoint, state, activity,
  pending_update, last_update, last_error}`.
  - `state`: `ready`, `update_pending`, `draining`, `activating`.
  - `activity`: `{chats_busy, chats_awaiting_input, workers, runs,
    delegations_open}`, maintained as counters (§4.1).
  - `pending_update`: `{to_version, policy, blocked_by}`.
- **`RequestUpdate { request_id, policy: when_idle | now }`** and
  **`CancelUpdate { request_id }`**: §3.4.
- Remote hosts are watched through Stage 7 `Hosts.Watch`. Stage 8 adds no
  remote lifecycle action.

### 2.6 Authorization per principal

Principals follow the master plan and CATALOG-PRINCIPALS. Stage 8 gives no
principal a power it does not have in v6.

| Operation | Local owner | Desktop shared bearer (another Mac) | Paired phone | MCP caller |
|---|---|---|---|---|
| `ReadFile` / `ListDir`, `workspace_uid` shape | yes, grant set | yes, grant set of this host's catalog workspaces | no | no |
| `ReadFile` / `ListDir`, legacy shapes | as v6 | as v6 (CATALOG-PRINCIPALS: not narrowed) | no | no |
| `ListDocuments` | yes | yes | no | no |
| `CreateArtifact` | yes | no (artifacts are written by the agent on the Mac that opens them) | no | no |
| `OpenInEditor` | yes | no (v6 has no remote editor, `S/content/actions.rs:135`) | no | no |
| `PrepareImage` | yes | yes (a laptop composing to a mini chat prepares on its own local agent in practice; the host does not refuse) | no | no |
| `OpenTerminalLogs` | yes | no | no | no |
| `Lifecycle.Watch` | full | `agent_version`, `protocol`, `capabilities`, `state` only (as `Hosts.Watch` shows) | only through the phone status API: `ready` and a fixed `reason` code | no |
| `RequestUpdate`, `CancelUpdate`, rollback, repair | yes | no | no | no |
| Preview child agent (§3.6) | yes | no | no | no |

Tests exercise each row with the local owner, the shared bearer over
loopback and over remote transport, a phone grant and an MCP token, plus an
unrelated canonical root, a symlink escape, a `..` path, a file swapped for a
symlink between check and open, and a checkout of another host or workspace.
The terminal-log URL is tested without the token, with another start's
token, and from a non-loopback address.

### 2.7 What stays in the client

Clipboard (`S/content/actions.rs:269-284`), native dialogs (the two
`prompt_for_paths` calls at `S/lib.rs:1158` and `S/work_sidebar.rs:3548`,
whose chosen path goes to the agent as a request), rendering (markdown, HTML,
Excalidraw and file pages from bytes the agent streamed), input, thumbnails
decoded in-process, and handing an authorized URL or file path to the
platform on an explicit click (`cx.open_url`). Plus the OS activation call of
D1.

**Save dialogs.** GPUI has no save or export dialog today (no
`prompt_for_new_path` anywhere). The master plan's per-gesture save grant is
therefore not built in Stage 8 (D7). The guard makes any future export go
through the agent.

## 3. Lifecycle

### 3.1 Who installs and updates the agent

- **First install and the Stage 8 transition: the owner-run installer.**
  `scripts/install-gpui.sh` gains one step after the bundle commit:
  `"$CURRENT/Contents/MacOS/gitterm-v6-agent" update --package "$CURRENT"`.
  - No agent installed, or an installed agent without `lifecycle_v1`: run
    the existing `install` (X1). This restarts the agent, as every v6
    install does. The script prints what is running first, from the
    agent's `Handshake.task_activity` when it answers, and requires
    `--restart-agent` when work is busy. Without it, the GPUI install
    completes and the agent update stays for the user to approve in GPUI
    or by re-running the script.
  - An agent with `lifecycle_v1`: send `RequestUpdate { when_idle }` with the
    installation recorded (§3.4), print the pending reason, and exit 0.
  - The script still quits the installed GPUI first (Stage 3 branch) and
    still quits and retires Iced (ICED-RETIRE-SCOPE). Plain
    `gitterm-v6-agent install` still never quits Iced.
- **Later updates: the running agent updates itself** on a local-owner
  `RequestUpdate`, from the verified package of its own installation (§3.4).
- **GPUI requests, never installs.** When GPUI's own build version is newer
  than `Handshake.agent_version` and the agent has `lifecycle_v1`, GPUI sends
  `RequestUpdate { when_idle }` once per connection. That keeps v6's
  automatic idle update, with the agent's own counters deciding "idle". The
  **Update now** button sends `{ now }`.
- **The mini and other remote hosts** keep their own supervisor and deploy
  recipe. GPUI shows "Update the agent on <host>" from `Hosts.Watch` and
  offers no remote action.
- **Preview and isolated launches** (`GITTERM_V6_CONFIG_DIR` or
  `GITTERM_V6_AGENT_CONFIG_DIR` set) never touch the user's service, as
  today (`S/task_host.rs:1022-1027`).

### 3.2 Health projection

One `Lifecycle.Watch` subscription per installation, held by a single
`AgentHealth` entity in GPUI. The Settings panel, the startup offer and the
status chip observe that entity and nothing else does. While connected,
GPUI runs no timer and no probe for lifecycle.

When the connection fails, GPUI classifies the failure once per attempt:

| State | How it is known | GPUI shows | Action |
|---|---|---|---|
| Not installed | No token file or no LaunchAgent plist for the pinned root | "The GitTerm agent isn't installed on this Mac." | **Copy install command** (clipboard) |
| Stopped | Plist present; connection refused or timed out | "The agent isn't running." | **Start agent** (D1). Single-flight per endpoint and root |
| Starting | Activation requested within the last 15 s | "Starting the agent…" | none |
| Authentication failure | Transport answers; token refused | "This Mac's agent token doesn't match. Run the installer to repair it." | **Copy install command** |
| Incompatible: agent older | Protocol lower, or a required capability missing | "Update the agent to use <feature>." | **Update agent** with `lifecycle_v1`; otherwise **Copy install command** |
| Incompatible: app older | Agent refuses the client floor | "Update GitTerm." | none |
| Update pending / draining / activating | `Lifecycle.Watch.state` | "Update to <v> waits for 2 workers and 1 busy chat." | **Update now**, **Cancel** |
| Ready | Stream connected | Version and activity in Settings | none |

Reconnect while down uses backoff (1, 2, 4 … 30 s), on the shared runtime,
plus an immediate attempt after **Start agent** or any user action that
needs the agent. Two GPUI windows or two clients starting together both send
the same `kickstart`; launchd starts the job once.

**Agent-down behaviour of views.** Read-only views keep their last
acknowledged content, marked stale. Content loads, **Open in browser**,
**Open in editor**, image attach and **Open terminal logs** are disabled
with the status above. An action clicked while the agent is down is not
queued for later, except the update request: GPUI keeps "update requested"
in memory and re-sends it with the same `request_id` on reconnect.

### 3.3 Starting the agent

The master plan allows the client OS activation and presentation APIs. On
macOS, activating an installed, booted-out LaunchAgent has no public API
that avoids `launchctl` without changing the install layout. Recommended
(D1): keep exactly `G6` as GPUI's only process launch, moved into one module
`S/os_activation.rs` that runs `/bin/launchctl` with literal arguments:
`print gui/<uid>/<label>`, then `bootstrap gui/<uid> ~/Library/LaunchAgents/<label>.plist`
if not loaded, then `kickstart gui/<uid>/<label>`. The label and plist path
are constants for the default root. Nothing else in GPUI may spawn. The
guard allowlists that file and checks the program literal.

It never installs, never writes the plist and never starts the agent for a
nondefault or isolated root. A custom root shows "Start the agent for
<root> with its supervisor."

### 3.4 Update, repair and rollback in the agent

The installer records the installation in `config.json` as `package_path`
(the GPUI bundle it installed from, `~/Applications/GitTerm GPUI.app` by
default). That is the only package the agent accepts.

**Package verification** (D3), all in the agent, off the executor:
`/usr/bin/codesign --verify --deep --strict <package>` succeeds; the
bundle identifier is `com.cree8.gitterm.gpui`; the bundle and its agent
binary are owned by the agent's user and not group- or world-writable; the
candidate's `--version` is newer (update) or equal (repair); and the
candidate's new `--store-support` output names every active store receipt
in the agent root (Stage 3, 4 and 6 handoffs). A failed check is a typed
`last_error` and nothing changes.

**Procedure**, one durable receipt `<agent root>/.agent-update.json`
`{request_id, from, to, package, sha256, policy, state, attempts, error}`,
written atomically at each state change (at most six writes per update):

1. `staged`: copy the candidate binary to `~/.local/bin/gitterm-v6-agent.next`,
   fsync, check its hash.
2. `update_pending` (policy `when_idle`): keep serving. Proceed when all
   activity counters reach zero. `now` proceeds at once.
3. `draining`: refuse new launches, chats and worker starts with
   "Agent updating". Run the orderly shutdown Stage 5 already has (guards
   interrupted, eight-second deadline). Workers end as
   **Interrupted · agent restarted** (WORKER-SURVIVES-RESTART). Terminals
   end and their panes are marked "agent restarted"
   (TERMINALS-AGENT-RESTART). Chats reattach or resume through 1(a)'s
   durable open.
4. `activating`: copy the current binary to `.prev`, rename `.next` over the
   executable, exit with code 75. launchd's `KeepAlive` restarts the job on
   the new binary. If the plist itself must change, the new binary is
   started first in its own session as `apply-update <receipt>` and performs
   `bootout`/`bootstrap`. Stage 5 slice 1 measured that a separate-session
   process survives both `bootout` and `kickstart -k`.
5. The new agent reads `activating` at start, binds, opens its stores and
   checks the receipts, then writes `done` with `last_update`. If it fails
   twice before writing `done`, and it has committed no store change, it
   restores `.prev`, writes `rolled_back` with the error and exits; launchd
   starts the old binary. A binary that has committed a store change never
   auto-restores.

An installer or GPUI retry with the same `request_id` resumes the same
receipt. A different `request_id` while one is in flight gets the in-flight
receipt.

**Repair** is `RequestUpdate` with an equal version: it re-verifies the
package, rewrites the plist and token permissions through the same
`install` code, and restarts. A broken install where the agent cannot start
is repaired by the installer.

**Rollback** is the owner-run `gitterm-v6-agent rollback`: it swaps `.prev`
back only when `.prev --store-support` covers every active receipt (D5).
Binaries from before Stage 8 lack that flag, so rollback across the Stage 8
transition is refused with the reason, as the one-way Stage 3, 4 and 6
activations already require. GPUI rollback (`install-gpui.sh --rollback`)
stays available (D4).

### 3.5 Mixed versions

| GPUI | Agent | Behaviour |
|---|---|---|
| Stage 8 | Stage 8, same build | Normal |
| Stage 8, newer build | Stage 8, older build | GPUI sends `RequestUpdate { when_idle }`. Views needing a newer capability show **Update agent** until done |
| Stage 8 | Before Stage 8 (no `content_v1`, `lifecycle_v1`) | Only reachable if the installer was skipped. Local content, artifacts, editor, image attach and terminal logs are disabled with "Update the agent: run the installer". Health comes from `Handshake`; **Start agent** works. No local fallback |
| Before Stage 8 (rolled back) | Stage 8 | The old GPUI works: every Stage 8 change is additive. It brings back its own helpers (log server, temp pages, editor spawn) and its 5 s loop, which never downgrades the agent (`older_than`). Stage 4 and 6 floors still apply |
| Stage 8 | Remote host before Stage 8 | Remote reads use the legacy `ReadFile`/`ListDir` shape (§2.2). Other Stage 8 actions do not apply to remote hosts |
| any | Agent refuses the client's floor | "Update GitTerm" |

### 3.6 Preview, Safe Mode and custom roots

- **Preview** gets its own agent: Stage 6 slice 4 has GPUI start a child
  agent on the scratch root. Stage 8 moves that spawn into the local agent
  (D11): a local-owner `PreviewAgent { root }` stream makes the local agent
  start `gitterm-v6-agent serve` on that root with ephemeral loopback ports,
  returns its endpoint and token file, and kills it when the stream ends.
  The root is validated with the existing storage-override refusal
  (`BIN/main.rs` tests `storage_override_refuses_desktop_ancestors_children_and_aliases`).
  `S/chat/preview_agent.rs` becomes a client of that agent. Preview's
  lifecycle panel shows the Preview agent's health and never activates the
  user's job.
- **Safe Mode** shows the health panel and allows the explicit **Start
  agent**, but never sends an automatic update request (D12).
- **Custom roots and addresses** come from `GITTERM_V6_AGENT_CONFIG_DIR` and
  the agent's `config.json`, discovered as today (`S/local_agent.rs:148-190`).
  One `AgentHealth` per pinned endpoint and root.

## 4. R4: fan-out, idle cost and real size

Real size: 70 panes, about 40 workspaces, thousands of saved chats, about
900 tasks with thousands of delegation records (the Stage 5 rehearsal used a
23.7 MB task store with 824 tasks), and a 10,000-event chat.

### 4.1 Health

| | v6 today (G2–G4), every 5 s | Stage 8 |
|---|---|---|
| Client, connected and idle | 1 Tokio runtime built and dropped, 1 token stat, 1 TCP connect, `Handshake` (executor mutex plus a walk of every delegation), `ListClaudeChats` (all chats plus all closed UIDs), and 1 process spawn (`--version`): 12 spawns and 24 RPCs a minute | 0 timers, 0 RPCs, 0 spawns |
| Agent, idle | Serves those 24 RPCs a minute | 0 work |
| On a real change | Seen up to 5 s late | One snapshot (under 1 KB) per subscriber, coalesced to at most 4 per second |
| Client, agent down | One probe every 5 s, with a runtime build | Backoff to one connect every 30 s; no runtime build, no spawn |

**Counters.** `chats_busy` and `chats_awaiting_input` change at the chat
state transitions the registry already makes. `workers`, `runs` and
`delegations_open` change at the executor's launch, exit and
delegation-status commits. Each is O(1) per transition. A debug-build check
compares counters with a full enumeration after each transition in tests;
production never enumerates for health.

**Redraw.** A health event notifies only `AgentHealth`'s observers: the
status chip, the Settings panel when it is open, and the startup offer. No
pane, sidebar or workspace bar observes it.

### 4.2 Logs

| | v6 with **Mirror:on** | Stage 8 |
|---|---|---|
| Idle, nobody browsing | Every 15 s, export every main terminal in every workspace, hidden ones included: about 70 export jobs, up to the scrollback of each (around 1 MB at 10,000 lines), so up to roughly 70 MB of string copies per round | 0 work. The listener sits idle |
| One page request | Reads the last snapshot | Renders one session's last ≤ 2 MB from its PTY scrollback, off the executor |
| Index request | All snapshots | Session names only |

No file is written per log event. The only log files are the agent's two
launchd logs, written as lines; rotation costs one `stat` per hour. Repeated
identical lines collapse per 60 s.

### 4.3 Content, artifacts and maintenance

- Opening one file: one `ReadFile` stream, at most 1.5 MB
  (`MAX_INLINE_WEBVIEW_BYTES`) in 64 KB chunks, channel depth 4, so at most
  256 KB buffered. Rendering stays on a GPUI worker thread, as today
  (`S/content/mod.rs:36-80`). Work is proportional to the file's size and
  never to the chat or store size.
- Listing: proportional to the entries of one directory. Files-tree
  expansion lists one directory per expand, as today.
- `CreateArtifact`: one write of the page; the sweep lists at most a few
  hundred entries.
- Turn snapshot maintenance: the same work as v6's sweep, but once per host
  instead of once per GPUI instance, and also with GPUI closed.
- Image preparation: one `sips` run per attached image, bounded to one
  concurrent preparation per principal.

### 4.4 Budget tests

- The unchanged 71-pane `idle_redraw_tests::big_workspace_attention_pulse_budget`
  (20 attention pulses, 2 base clock ticks, at most 22 raw spine renders in
  ten idle seconds).
- `health_event_renders_only_status_views`: at 70 panes and 40 workspaces,
  100 health changes cause zero renders outside the three status views.
- `idle_lifecycle_does_no_work`: ten connected idle minutes (simulated
  clock): zero lifecycle RPCs, zero process spawns, zero timers registered
  by lifecycle code.
- `idle_health_never_enumerates`: an agent with 5,000 closed chats and 3,000
  delegation records serves `Lifecycle.Watch` for ten idle minutes without
  calling `ListClaudeChats`, the closed-UID set or a delegation walk
  (instrumented counters).
- `terminal_logs_idle_zero`: Mirror on, 70 sessions, no request for ten
  minutes: zero exports.
- The agent idle CPU budget from Stage 7, re-run with Stage 8 on.

## 5. Slices, in order

Every slice passes the root gate (`cargo fmt -- --check`, `cargo clippy -- -D
warnings`, `cargo clippy --features excalidraw -- -D warnings`, `cargo test`,
`cargo test --features excalidraw`) and the GPUI gate from ci.yml, with real
exit codes. Each test listed fails if its slice is reverted.

**0. Re-pin and measure.** On `v6` with 1(a–d) and Stages 2–7 merged:
re-pin every reference; confirm L5, E2, E6, E7, W5 and the Stage 7
turn-snapshot reads are gone or moved, and report any survivor to the
coordinator as that stage's gap; re-check for lifecycle metadata (§1.6);
measure v6's loop (spawns per minute, `ListClaudeChats` size, delegation walk
time) and the agent restart time for exit-under-`KeepAlive` and
`kickstart -k` on this Mac. No code.

**1. Health projection (agent, additive).** Counters, `Lifecycle.Watch`,
`lifecycle_v1`.
- `health_counters_match_enumeration`: random chat, worker, run and
  delegation transitions; counters equal a full enumeration after each.
- `health_streams_only_on_change`: no event without a transition; a burst of
  50 transitions yields at most one event per 250 ms.
- `idle_health_never_enumerates` (§4.4).
- `watch_projection_per_principal`: the §2.6 row.

**2. Content reads with grants (agent, additive).** `workspace_uid` shape on
`ListDir`/`ReadFile`, `signature`, `ListDocuments`, `content_v1`.
- `grant_set_reads`: workspace directory, repo, task checkout, document root,
  guidelines file and provider config root succeed; an unrelated root, `..`,
  symlink escape, another workspace's checkout and another host's UID fail.
- `read_swap_race_refused`: a file replaced by a symlink between canonicalise
  and open is refused (dev/ino mismatch).
- `read_stream_bounded_and_cancellable`: a 50 MB file stops at the cap with
  `truncated`; dropping the stream stops reads within one chunk.
- `legacy_shapes_unchanged`: the existing `list_dir_*` and `read_file_*`
  tests pass unmodified.
- The principal rows of §2.6.

**3. Artifacts, editor, images, logs and maintenance (agent, additive).**
`CreateArtifact`, `OpenInEditor`, `PrepareImage`, terminal-log listener and
`OpenTerminalLogs`, agent log rotation, hourly maintenance tick with turn
snapshots, D10's location move, `artifacts_v1`, `logs_v1`.
- `artifact_written_by_agent_and_swept`: file mode 0600 in a 0700 directory,
  agent-chosen name, 25 h old artifacts removed on the next create, the
  201st oldest removed; a retry with the same `request_id` returns the same
  path and writes nothing.
- `editor_launch_from_settings`: a fixture editor script records its argv
  and environment; an outside-grant path is refused; a non-zero exit inside
  the window is reported.
- `prepare_image_matches_v6`: the v6 fixture images produce byte-identical
  payloads to the current GPUI pipeline; scratch is removed on success,
  failure and cancel.
- `terminal_logs_on_request`: pages only with the start's token, only from
  loopback, only while the setting is on; 2 MB cap; zero exports while idle.
- `agent_logs_rotate`: a 21 MB stderr log is rotated at start and on the
  tick; fd 2 writes land in the new file.
- `turn_snapshots_maintained_without_clients`: with no client connected,
  expired snapshots are removed after the tick and after a chat closes.
- One-time data move (D10): `turn_snapshots_move_once`: the desktop
  `turn-snapshots/` is renamed into the agent root before chats are
  admitted, with a receipt; a second start does nothing; a failure leaves
  the source in place and the recorder on the source path.

**4. Update, repair and rollback (agent and installer).** Receipt state
machine, package verification, drain, exit-and-restart, `apply-update`,
`update`, `rollback`, `--store-support`, `package_path`, the
`install-gpui.sh` step. Tests use a fake supervisor (the existing
`Launchctl` trait, `BIN/install.rs:14`) and package fixtures.
- `update_waits_for_idle`: `when_idle` with two workers stays pending and
  reports `blocked_by`; it proceeds when the counters reach zero.
- `update_now_interrupts_once`: live workers become Interrupted once
  (Stage 5 path); terminal panes are marked "agent restarted".
- `package_trust`: wrong path, wrong identifier, broken signature,
  group-writable bundle, older version and missing store support are each
  refused with their own error.
- `update_receipt_resumes`: a crash at each state resumes the same receipt;
  an installer retry with the same `request_id` resumes; two clients
  requesting together get one receipt.
- `failed_activation_restores_prev`: a candidate that fails to start twice
  before `done` is replaced by `.prev`; one that committed a store change is
  not.
- `rollback_requires_store_support`: refused for a `.prev` without the flag.
- `install_script_updates_agent` (`tests/gpui-bundle-scripts.sh`): no agent
  → `install`; busy old agent without `--restart-agent` → GPUI installed,
  agent untouched, message printed; `lifecycle_v1` agent → `RequestUpdate`.
- Restart with live attempts: the Stage 5 restart fixture runs through an
  update and every attempt ends Interrupted with its checkout released on
  proof.

**5. GPUI cutover.** Viewer, Files tree, plans viewer and folder picker read
through §2.2. **Open in browser** uses `CreateArtifact`; **Open in editor**
uses `OpenInEditor`; attachments use `PrepareImage` with in-process
thumbnails; Mirror toggles the `HostSettings` field and **Open terminal
logs** opens the URL; `AgentHealth` and §3.2's states replace the loop;
`S/os_activation.rs` holds G6; `G/macos.rs` uses `cx.open_url`; Preview uses
`PreviewAgent`. Delete L1–L4, W1–W3, E1, E4, M1, G2–G5 and the GPUI side of
E5.
- `viewer_reads_through_agent`: an isolated GPUI with a fixture agent opens a
  file, a plan and a folder; the agent records each request; the GPUI
  process opens no file under the fixture workspace (file-access probe).
- `open_in_browser_writes_nothing_locally`: the opened URL is under the
  fixture agent root's `artifacts/`; `$TMPDIR` gains no `gitterm-gpui-*`.
- `lifecycle_states`: fake transports for each §3.2 row show the right text
  and action; **Start agent** calls the activation module once for two quick
  clicks; isolated roots never call it.
- `gpui_requests_update_when_newer`: a newer GPUI build against an older
  `lifecycle_v1` fixture sends one `RequestUpdate { when_idle }` per
  connection and never runs a binary.
- The §4.4 budget tests.

**6. Guard.** Extend `scripts/check-agent-only-host-apis.sh` and add a GPUI
source and dependency test:
- Gate behind core's `agent-host` feature, and add compile probes for:
  `log_server::start_server`, `start_server_on`, `editor::launch_command`,
  `turn_snapshots::maintain`, `maintain_cancellable`, `file_page` writers
  and any artifact writer.
- `gpui_spawns_only_os_activation`: outside `cfg(test)`, no
  `std::process::Command`, `tokio::process`, `posix_spawn` or `libc::fork`
  in any GPUI crate except `S/os_activation.rs`, whose only program literal
  is `/bin/launchctl`.
- `gpui_binds_nothing`: no `TcpListener::bind`, `warp::serve`, `axum::serve`,
  `ListenerBind` or `UnixListener::bind` outside `cfg(test)`.
- `gpui_writes_no_artifacts`: no `std::fs::write`, `File::create`,
  `OpenOptions::…write/create/append`, `tempfile::`, `create_dir_all`,
  `rename` or `remove_*` outside `cfg(test)` except `G/stderr_log.rs` (D9)
  and the files a named earlier-stage exception lists (OS-protected connect
  credentials are Keychain, not files).
- Each check has a negative control: a planted call in a fixture source
  string fails it.
- `client_process_and_file_audit`: an isolated GPUI launch with a fixture
  agent runs launch, Start (fake activation), content open, Open in browser,
  Open in editor, image attach, Mirror on and Open terminal logs, an update
  request, and quit. It asserts no child process other than the fake
  activation, no listener, and no new file outside the fixture agent root
  except `gpui.stderr.log`.

**7. Agent-down behaviour and release proof.**
- An isolated GPUI launch and quit with no agent creates no file except
  `gpui.stderr.log`, no listener and no child process.
- With the agent stopped, booted out, with a bad token and with an old
  fixture binary: each §3.2 state appears, stale views stay readable, and
  every disabled action names its reason.
- Closed-desktop: with no client, terminal logs serve, turn snapshots are
  maintained, artifacts are swept, and a pending `when_idle` update applies
  when work ends.
- Mixed versions (§3.5), including an old remote Mac reading through the
  legacy shapes.
- The §4.4 budgets and build, test, lint and format with real exit codes.

## 6. Behaviour changes versus v6

1. **GPUI no longer installs or updates the agent.** First install and the
   Stage 8 transition run from `install-gpui.sh`; later updates are done by
   the agent itself on GPUI's or the installer's request. Automatic update
   when idle is kept, now judged by the agent's own counters.
2. **`install-gpui.sh` also updates the agent.** It no longer leaves the
   agent for GPUI's next launch. When work is busy it needs
   `--restart-agent`, or the update waits.
3. **An update still restarts the agent**, as in v6: workers end Interrupted
   and can be resumed, terminals restart, chats reattach. A `when_idle`
   update now waits for the agent's real activity instead of two 5 s probes.
4. **Agent rollback** exists as `gitterm-v6-agent rollback`, limited to a
   `.prev` that supports every active store receipt. A failed update start
   restores `.prev` automatically.
5. **Terminal logs** are served by the agent on an OS-assigned port behind a
   per-start capability URL, opened from **Open terminal logs**. The fixed,
   unauthenticated 33030–34029 port band ends, so bookmarks break. Pages are
   rendered on request and work with GPUI closed. The plans/docs and
   `/file` HTTP routes are gone.
6. **Open in browser** pages are written by the agent into its root and
   removed after 24 h, instead of piling up in `$TMPDIR`.
7. **Open in editor runs the editor as the agent's child**, with the
   launchd environment (PATH from the plist). An editor that needs a login
   shell's environment can behave differently.
8. **File viewing, the Files tree, the plans viewer and the folder picker
   read through the agent.** With the agent down, they show their last
   content as stale and cannot load new files. Paths outside the workspace's
   grant set are refused; v6's fallback to the current terminal's directory
   (`S/content/session.rs:781`) applies only when that directory is inside
   the grant set.
9. **Attaching an image needs a ready agent**, which prepares it with the
   same `sips` settings.
10. **Agent logs rotate** at 20 MB and repeated lines collapse; v6 lets
    them grow.
11. **Turn snapshot cleanup runs once per host in the agent**, also with
    GPUI closed, and the snapshots live in the agent root (D10).
12. **Distinct down states**: not installed, stopped, authentication
    failure, agent too old, app too old and update pending each have their
    own text and action. **Repair** is no longer a GPUI reinstall.
13. **Preview's agent is started by the local agent**, so Preview needs the
    user's agent running.
14. **Safe Mode shows the agent status** and allows Start; v6 hid the panel.

## 7. Decisions

All are coordinator calls with a recommendation unless marked **owner**.

1. **D1 · OS activation from GPUI.** Keep one module that runs
   `/bin/launchctl print|bootstrap|kickstart` with literal arguments for the
   default root, allowlisted by the guard. Alternatives: move to
   `SMAppService` (changes the install layout and needs a real signing
   identity), or launchd socket activation (does not cover a booted-out
   job). *Technical.*
2. **D2 · Who installs and updates.** The installer script for first install
   and the transition; the agent's own `RequestUpdate` afterwards; GPUI only
   requests. *Technical.*
3. **D3 · Package trust.** Ad-hoc signature integrity, the recorded
   installation path, the bundle identifier, owner-only permissions,
   monotonic version and store-receipt support. There is no Developer ID,
   so the signature proves integrity, not origin. *Technical; tell the
   owner* that a Developer ID would be needed for origin checks.
4. **D4 · No Stage 8 client floor.** GPUI rollback to a Stage 7 build keeps
   working; its helpers return while it runs. *Technical.*
5. **D5 · Agent rollback** only to a `.prev` that reports support for every
   active receipt; automatic restore only before the new binary commits a
   store change. *Technical.*
6. **D6 · Terminal log server.** Keep it, in the agent, behind a capability
   URL on an OS-assigned port; drop the unused plans/docs and `/file`
   routes. Alternative: retire it, since GPUI never showed its URL.
   *Technical; tell the owner* (README and any bookmark change).
7. **D7 · Save-dialog grant not built.** No GPUI save or export dialog
   exists; the guard keeps any future one agent-side, and that feature
   brings the master plan's per-gesture grant with it. *Technical.*
8. **D8 · Image attachments.** Agent `PrepareImage` keeping `sips`
   (byte-identical output). Alternative: in-process resize with the `image`
   crate in GPUI (no agent dependency, but different encoder output and
   EXIF/ICC handling). *Technical.*
9. **D9 · GPUI's own stderr log. Owner.** It is GPUI's diagnostic output,
   not application state, and it matters most when the agent is down.
   Recommended: keep `gpui.stderr.log` as the single allowlisted client file
   (20 MB, one rotation). Alternative: send client diagnostics to the agent,
   which loses them exactly when the agent is unavailable.
10. **D10 · Turn snapshot location.** Rename `turn-snapshots/` into the agent
    root once, at the first Stage 8 agent start before chats are admitted,
    with a receipt, following the Store handoff rule. Alternative: keep the
    desktop path as an explicit agent root, as Stage 6 O11 did for
    worktrees. *Technical.*
11. **D11 · Preview children are supervised by the local agent.** This
    amends Stage 6 slice 4, which had GPUI spawn them. *Technical.*
12. **D12 · Safe Mode** shows status and allows the explicit Start, never
    the automatic update request. *Technical.*

Skipped, named once: recording retention (v6 has none), a remote update
action for the mini (its own supervisor), an agent log viewer inside GPUI
(the platform opener shows the file), and a file watcher for the viewer
(Stage 7 `Repo` deltas cover reloads).
