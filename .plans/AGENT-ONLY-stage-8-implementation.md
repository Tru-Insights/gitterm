# TRU-150 · Stage 8 implementation: content, helper processes and agent lifecycle

**Implementation plan, revision 5.**

Revisions 2–3 established pre-drain package self-checks, failed-package
suppression, terminal-aware idle updates, bounded client launchctl
activation and a hardened log URL. They also kept v6's workspace folder
as the terminal directory, limited Preview compatibility to two argument
vectors and checked content grants on descriptors by `(dev, ino)`.
Revision 5 incorporates the independent 12-26 review of the supervised
update guard, including R1–R26 (§§3.1, 3.2, 3.4 and 3.5). The guard
stays armed across the installer handoff identified in the §3.4 audit.

The source of record is Stage 8 of the agent-only master plan
(`AGENT-ONLY-master-plan.md` at `dcf7b315`), with its Principal model, Store
handoff and Done checklist. This plan also builds on:

- the Stage 2(c) plan (Iced runtime deleted; `iced_retirement.rs`,
  `desktop_install.rs`, `install-gpui.sh` and ICED-RETIRE-SCOPE stay);
- the Stage 5 plan in this tree (WORKER-SURVIVES-RESTART: a restart
  interrupts workers; Resume is explicit);
- the Stage 6 plan at the Stage 7 batch pin: subsystem readiness, the isolated Preview
  agent (slice 4, O5), recordings moved with the browser profile (O2), and
  the log server handed to Stage 8 (§1.7);
- the Stage 7 plan at the Stage 7 batch pin: `Hosts.Watch` for remote host
  health, `Repo` feeds limited to the active workspace on each client (its
  D1), and Files/folder-picker reads handed to Stage 8 (its §1.6);
- the owner decisions AGENT-ONLY, AGENT-OWNS-ALL, ICED-RETIRE-SCOPE,
  TERMINALS-AGENT-RESTART, WORKER-SURVIVES-RESTART, CATALOG-PRINCIPALS,
  MACS-EDIT-EACH-OTHER and STAGE3-CUTOVER-NOTES in `docs/agent-only.md`.

This plan does not restate those documents.

**Line references** are pinned to `56625bff` on
`task/TRU-150-stage-7-batch` (PR #527), which contains Stages 1–7 through the
Stage 7 batch, with its audit still separate. The Stage 6 and Stage 7 plans
in that tree supersede the source pins used in revision 3. The master-plan
commit above is the historical design reference.

**Revision 4.**

- §1.8 records the earlier-stage marker, Preview seed and terminal
  instruction changes. Production review reads,
  marks, task and browser listeners, app-hosted providers and PTYs have
  moved. The remaining source fixtures are identified separately.
- P2 is `serve --preview-tasks <scratch>`. §3.6 and the guard use the actual
  bootstrap environment. The agent binds port 0 internally. Both old
  spawn paths currently have the installed-binary fallback D11 removes.
- `ListDir` is unary. The existing streamed `ReadFile` also excludes
  private service credentials, which the descriptor-based replacement
  must preserve. Legacy reads to old remote agents omit the Stage 8 header.
- After the Stage 7 cutover the old lifecycle probe still enumerates
  Claude chats and closed IDs. Its delegation walk depends on task
  ownership, and the production probe uses the authenticated endpoint.
  Slice 1 advertises `lifecycle_v1` for Watch. Slice 4 advertises
  `agent_update_v1` when the update RPCs are available.
- D9 approved keeping `gpui.stderr.log` as GPUI's own diagnostic file.
  W7 remains the separately approved Safe Mode recovery marker.
  §5 slice 0 records scratch launchd results and the Rust clock source.

Slices 1–4 build on the Stage 6 agent. Slice 5 uses Stage 7's `Hosts.Watch`
for remote health. Viewer reloads do not use Stage 7's Repo feeds (§2.2).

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
| L1 | `S/task_host.rs:236,551-589,768-771,875-901` | GPUI, Live and Preview | Unauthenticated loopback HTTP on 33030–34029 for Live, ephemeral for Preview or fixture launches (`C/log_server.rs:11-12,72-91,127-185`) | Delete the desktop listener. Terminal logs come from the agent (§2.4) |
| L2 | `C/log_server.rs:94-124` routes `/`, `/tab/{id}`, `/file/{id}`, plus `C/plans.rs` document routes | core, run by GPUI | `/file/{id}` has no GPUI writer. Plans/docs routes have no GPUI reader: the GPUI plans viewer reads files natively | `/` and `/tab` move to the agent log route. `/file` and the plans routes are dropped (D6) |
| L3 | `S/view_preferences.rs:161-178` (`toggle_log_mirroring`, saves `terminal_log_mirroring_enabled`), `:182-297` (`sync_log_mirroring`) | GPUI | When **Mirror:on** (`S/bottom_panel.rs:180-186`), exports every main terminal in every workspace, hidden ones included, every 15 s (`:287`) into L1's memory | Deleted. The setting becomes a `HostSettings` field the agent reads (Stage 4 owns settings). No export loop |
| L4 | `S/lib.rs:1565-1581` | GPUI | Pushes the active workspace's `plans_dir`/`docs_dir` into L1 on every visibility pass | Deleted with L1 |
| L5 | `A/server/preview_tasks.rs`; `A/server/preview_agent.rs` | Agent | Task and browser MCP bind in the agent. The supervised Preview child binds its own ephemeral listener; the GPUI startup listener is L1 | Moved in 1(b) and Stage 6 slice 7. Preview supervision in 5C-2 |
| L6 | `S/task_host_mirror.rs` | GPUI client | Mirror reconnect uses the agent. The former `resume_task_host` and `resume_browser_host` binders are gone, including from fixtures | Moved in 1(b) and Stage 6 slice 7 |

### 1.2 Client artifact writes and temp files

| ID | Where | Process | Today | Destination |
|---|---|---|---|---|
| W1 | `S/content/actions.rs:81-87` (`browser_out_dir` = `$TMPDIR`), `:94-123` (`browser_page` writes `gitterm-gpui-<stem>_{preview,file}.html`, `:120-121`) | GPUI | **Open in browser** for a local file writes a rendered page to `$TMPDIR`, never removed | `CreateArtifact` (§2.3). The agent writes it under its root and sweeps it |
| W2 | `S/content/actions.rs:225-267` (`open_viewer_in_browser`; remote HTML to a kept `tempfile`, `:239-252`) | GPUI | Same, for remote content | `CreateArtifact` from the bytes the viewer already holds |
| W3 | `CH/view/attachments.rs:35-66` (`Scratch` 0700 dir in `$TMPDIR`), `:82-92` (`/usr/bin/base64 -D`), `:225-265` (`/usr/bin/sips` resize/re-encode, then `base64`) | GPUI | Composer and sent-image thumbnails go through temp files and three helper processes | `PrepareImage` (§2.3, D8). Thumbnails decode in-process with the `base64` crate GPUI already uses (`S/content/mod.rs:189-195`) |
| W4 | `G/stderr_log.rs:4-6,29-62` | GPUI | Redirects GPUI stderr to `<desktop root>/gpui.stderr.log`, rotated at 20 MB at start | D9 approved this client diagnostic file |
| W5 | `S/content/session.rs:557-565`; `gpui/crates/review/src/view/aggregate.rs:321-349` | Agent or Preview memory | Live submits viewed marks to Stage 4; Preview holds marks in memory | Moved in Stage 4 |
| W6 | `S/lifetime.rs` | GPUI and legacy import | The desktop keeps the lifetime lock and in-memory drain barrier. Preview startup can still inspect a legacy `.gpui-shutdown-pending` marker | Slice 6 retired the desktop write and unlink. The agent's task-store import still checks the legacy file (§1.8) |
| W7 | `S/safe_mode.rs:33-39` (`LaunchMarker::begin` writes a UUID token to `<root>/startup-launch`; cleared after 60 s or at quit, `:40-56`) | GPUI, every launch | A marker left by a crashed launch starts the next launch in Safe Mode | **Exception, kept.** It detects GPUI's own crash loop and has to work while the agent is down. It is the guard's second client-file exception, after `gpui.stderr.log` (D9): one file of 36 bytes, written only by `S/safe_mode.rs` |
| W8 | `A/server/preview_agent.rs`; `S/task_host_preview.rs` (compatibility) | Agent and GPUI compatibility | The supervising agent creates private scratch space and copies the desktop task seed into the child’s scratch `desktop/tasks.json`. The app-run path seeds its own scratch tree until Stage 9 | Moved in 5C-2 (§3.6) |
| W9 | Terminal launch preparation | Agent | The agent builds the shell and removes each terminal's instruction directory when its process exits | GPUI has no instance directory to create or remove |
| W10 | `S/sessions.rs:3225-3237` | GPUI | **Recreate directory & resume** creates the saved conversation directory when the user explicitly selects that action | Agent, in the resume operation for the owning host (§5 slice 5) |
| W11 | `S/startup_retry.rs` | GPUI startup | A successful automatic startup retry leaves an empty `gitterm-v6-startup-<uuid>` file in the account's Darwin temporary directory | **Exception, kept.** The matching relaunch removes the 0-byte file and carries the spent retry in its restart arguments (§3.2) |

### 1.3 Editor, URL and command launches

| ID | Where | Process | Today | Destination |
|---|---|---|---|---|
| E1 | `S/content/actions.rs:170-191` → `C/editor.rs:82-110` (`launch_command`, `tokio::process::Command::new(program)`) | GPUI | **Open in editor** spawns the configured editor (`S/work_sidebar.rs:2231,2363`, `S/content/session.rs:989`). Local workspaces only (`actions.rs:135`) | `OpenInEditor` (§2.3), run by the agent from `HostSettings.editor` |
| E2 | `S/content/actions.rs:146-169,194-216`; `S/lib.rs:2314-2330` | Agent PTY | The app submits editor-in-terminal as a terminal launch | Moved in 1(d); the Stage 8 guard preserves agent ownership |
| E3 | `S/content/actions.rs:48-71` (`open_file` → `cx.open_url(file://…)`); `cx.open_url` at `S/work_sidebar.rs:1464`, `S/lib.rs:4896`, `S/terminal_setup.rs:256`, `S/content/window.rs:180,506`, `S/content/session.rs:399` | GPUI | Platform opener on a click | **Stays in the client** (presentation). Only the URL's source changes (W1/W2) |
| E4 | `G/macos.rs:24-38` | GPUI dev terminal window | Spawns `/usr/bin/open -- <url>` from a background thread | `cx.open_url` (no spawn) |
| E5 | `A/server/preview_agent.rs`; `S/chat/preview_agent.rs` and `S/task_host_preview.rs` (compatibility) | Agent and GPUI compatibility | Two child-agent launches, P1 and P2 | The local agent supervises them as of 5C-2 (D11, §3.6) |
| E6 | `S/chat/provider.rs:185-218,277-305,733-750`, `S/chat.rs:2763-2778`, `gpui/crates/terminal/src/lib.rs:12-13` and `pty.rs:62` | Agent in shipped GPUI | The old provider launch has a fixture caller only. The local PTY is gated to tests or the explicit `test-local-pty` fixture feature | Moved in 1(a–d); keep the shipped dependency and source guards |
| E7 | `S/task_host_mirror.rs`; `A/task_host.rs` and `C/task_host/exec/` | Agent | The desktop delegation runner `S/task_host_runs.rs` is gone; the agent owns task execution | Moved in 1(b) |

### 1.4 Log and recording maintenance

| ID | Where | Process | Today | Destination |
|---|---|---|---|---|
| M1 | `S/chat/background.rs` (one-off maintenance requests); retention `C/turn_snapshots.rs` (14 days) | Agent | GPUI only asks for maintenance. The agent deletes snapshots from `<desktop root>/turn-snapshots` and cleans up private temporary artifacts. | Agent startup and hourly sweeps and close hook. GPUI requests cleanup when a workspace is marked Done or a saved chat has no live recorder (§2.4, D10). |
| M2 | `BIN/install.rs` (`StandardOutPath`/`StandardErrorPath` = `agent.{stdout,stderr}.log`) | launchd, agent | The agent keeps the inherited logs open in append mode. | The agent copies to `.1` and truncates the active log (§2.4). |
| M3 | Browser recordings (`recordings/`) | agent (Stage 6 moves them) | No retention anywhere in v6 | **Skipped.** v6 has no recording retention and nobody asked for one |
| M4 | GPUI stderr log rotation (`G/stderr_log.rs:65-90`) | GPUI | Rotation at start | Follows W4 |

### 1.5 Agent lifecycle in GPUI

`S/agent_lifecycle.rs` is mounted as `local_agent::lifecycle` (`S/local_agent.rs:2-3`).

| ID | Where | Today | Destination |
|---|---|---|---|
| G1 | `S/task_host.rs:700-710` | Starts the loop for Live, non-Safe-Mode, default-root launches (`S/agent_lifecycle.rs:379-380`); agent-root overrides also suppress it | Replaced by one `Lifecycle.Watch` subscription per installation (§3.2) |
| G2 | `agent_lifecycle.rs:383-452` | Every 5 s (`:439-451`, 20 × 250 ms) on a background thread: builds a `System` (`:404-413`) and runs `check` | Deleted |
| G3 | `S/agent_lifecycle.rs:77-152` (`probe`) | Stats the credential file, builds a new Tokio runtime, connects, handshakes, and calls `ListClaudeChats` (Claude chats plus closed UIDs, `A/server.rs:2544-2563`). When the agent owns tasks, the relevant Handshake path walks the delegation store under the executor mutex (`A/server.rs:1665-1669`, `A/task_host.rs:1197-1214`) | Agent counters (§3.2). No enumeration on an idle check |
| G4 | `agent_lifecycle.rs:154-167` (`bundled_version`) | Spawns `<bundle>/gitterm-v6-agent --version` on **every** cycle while the agent runs (`check`, `:303`): about 12 process spawns a minute | The client compares its own build version with the agent's `Handshake.agent_version`. No spawn |
| G5 | `agent_lifecycle.rs:176-191` (`install_binary`), `:331-352` | Runs the bundled `gitterm-v6-agent install` on click, or automatically after two idle checks when the agent is older | Agent self-update (§3.4) or the installer (§3.1) |
| G6 | `agent_lifecycle.rs:204-240` (`start_installed`) | `/bin/launchctl print`, `bootstrap`, `kickstart` | Kept as the one allowlisted OS-activation call (D1) |
| G7 | `agent_lifecycle.rs:246-267` (`version_key`, `older_than`) | Version ordering, never downgrades | Moves to the agent's update check. The client keeps a copy for the "agent older than this app" comparison |
| G8 | `agent_lifecycle.rs:356-378,454-494` (`request`, `panel`) | Status and one action button in Settings and the startup offer; hidden in Preview and Safe Mode | Kept as the presentation of §3.3 |

### 1.6 Agent-side lifecycle today

| ID | Where | Today |
|---|---|---|
| X1 | `BIN/main.rs:55-70`, `BIN/install.rs:35-54,108-194` | Copies itself into `~/.local/bin`, keeps `.prev`, creates the token and config, then writes the LaunchAgent plist and runs bounded `bootout`/`bootstrap`. Retires Iced only if already closed |
| X2 | `scripts/install-gpui.sh:51-68,127-153` | Stages and verifies GPUI, asks installed GPUI and Iced to quit, rotates three bundle backups, and retires Iced. It does not install or update the agent |
| X3 | `scripts/bundle-gpui.sh:61` | Ad-hoc signature (`codesign -s -`). There is no Developer ID |
| X4 | `A/server.rs` (`handshake`, `list_dir`, `read_file`), `A/server/content.rs` (macOS content admission) | Handshake sends protocol, capabilities and task activity. `ListDir` is unary and `ReadFile` streams chunks. The absolute-workspace legacy shape uses Stage 3 admission; `ReadFile` refuses private service credentials |

**Lifecycle metadata to import.** None found in the settings schema
(`C/settings.rs`) or desktop startup. The loop keeps status in memory
(`S/agent_lifecycle.rs:46-51,383-452`) and discovers the endpoint and token
file via the existing agent configuration. The on-disk launch and recovery
markers have no update or lifecycle receipt.

### 1.7 Assigned to other stages (checked by the Stage 8 guard)

- Viewer, Files and folder-picker **directory reads and file content**:
  Stage 8 (this plan, §2.2), as Stage 7 §1.6 assigned.
- Review reads of turn snapshots go through Stage 7 `Repo.Review`
  (`S/content/session.rs:566-571`,
  `gpui/crates/review/src/view/aggregate.rs:200-217`,
  `A/repo_feed/reads.rs:226-239`). The read-only native collector is test-only.
- Speech-to-text model files and inference: Stage 9.

**Stage 7 at `56625bff`.** `Repo.WatchCheckout` demand is the active
workspace on each client (Stage 7 §2.2 and D1): inactive workspaces hold no
feed. A delta also names only files whose git status entry changes, so a
second edit to a file that is already modified sends nothing, and files
outside a checkout (document roots, the guidelines file, provider config)
never appear. Viewer reloads therefore cannot come from those deltas. That
matches v6: the GPUI viewer reloads only when a file is opened again, in any
window, by comparing size and mtime (`S/content/window.rs:249-265`; content
surfaces are window-owned, so pop-out windows run the same code), and remote
content always reloads. Stage 8 keeps that trigger (§2.2), so reloads in
pop-out windows and in inactive workspaces behave as in v6.

### 1.8 Slice 0 inventory survivors

- **W6 (Stage 6).** Slice 6 removed GPUI's marker write and unlink. The
  lifetime lock covers the named in-memory drains. Preview retains the
  read-only validation of recorded launch identities. In Live, recovery is
  handled by the agent's import. A legacy marker remains untouched by GPUI.
- **W8 (1(b)/2(c)).** The agent creates and seeds Preview task scratch as
  of 5C-2. The compatibility launcher still seeds `desktop/tasks.json`
  from the desktop task store. The former Iced-specific `seed_copy`
  survives only under `cfg(test)`.
- **W9 (1(b)).** Slice 6B moved shell integration and terminal instructions
  into agent launch preparation. The GPUI task-host reaper drains terminals
  and holds the lifetime lock until shutdown finishes.

The earlier owners removed L5/L6 and E7, moved E2 to the agent PTY and
W5 to Stage 4, and moved the turn-review read to `Repo.Review`. E6's old
provider path remains a fixture (`S/chat.rs:2763-2778`,
`S/chat/provider.rs:185-218,277-305,733-750`), as does the native PTY
(`gpui/crates/terminal/src/lib.rs:12-13`, `pty.rs:62`). Review's direct
turn read is likewise test-only (`gpui/crates/review/src/host.rs:13-14`,
`view/aggregate.rs:203-210`). These fixtures are outside the shipped boundary.

## 2. Agent endpoints

### 2.1 Rules for every Stage 8 contract

- **Additive.** New fields and RPCs in `proto/gitterm/agent/v6/agent.proto`.
  No existing field, number or RPC changes meaning.
- **Capabilities**, each advertised only when served: `content_v1`,
  `artifacts_v1`, `logs_v1`, `lifecycle_v1`, `agent_update_v1`. Clients send
  `gitterm-stage8: v1`, following the Stage 7 pattern.
- **Request IDs.** Every mutation (`CreateArtifact`, `OpenInEditor`,
  `RequestUpdate`, `CancelUpdate`) carries a principal-scoped `request_id`.
  A retry with the same ID returns the original receipt, including after a
  reconnect. The receipt table is in memory, capped at 256 entries, except
  the update receipt (§3.4), which is a file. An **automatic** update
  request (GPUI's newer-build request, the installer's default) does not
  pick a random ID: its `request_id` is `auto:` plus the SHA-256 of
  `from_version`, `to_version` and the package binary's SHA-256. GPUI
  restarts, reconnects and installer re-runs for the same package therefore
  land on the same receipt.
- **Off the executor.** File I/O, rendering, image preparation and process
  spawns run on blocking workers. No lock is held across I/O.
- **Cancellation.** Dropping a stream stops the read at the next chunk. A
  cancelled `PrepareImage` or `CreateArtifact` deletes its partial output.

### 2.2 Content: reads with path grants

The unary `ListDir` and streaming `ReadFile` enforce containment through
`A/server/content.rs` and `A/server/content_fd.rs` on macOS. Remote
workspaces use them (`S/remote_client.rs:399-433,754-769`;
`C/remote/source.rs:88-165`).
Stage 8 extends both RPCs:

- `ListDirRequest` and `ReadFileRequest` gain `workspace_uid`, `root_id` and
  `relative_path`. When `workspace_uid` is set, the agent resolves the
  workspace in its catalog and the root from the workspace's **grant set**,
  never from a caller-supplied path. The fixed root IDs are `workspace`,
  `plans`, `docs` and `guidelines`. The app uses an opaque repository
  selector, `task:<task ID>` or `provider:<listed file path>` to select
  agent-owned entries. The agent also accepts the earlier
  `repo:<catalog path>` selector for compatibility. The relative path
  for a named file grant is its listed basename.
- The **grant set** of a workspace is: its directory, its granted repos and
  its live task checkouts (Stage 3 admission), and its document roots
  (`workspace_config::document_roots`, today's plans and docs). It also
  holds named **file** grants for the files v6 previews outside those
  roots: the shared guidelines file (`S/content/session.rs:757-763`) and
  each provider configuration file the agent sidebar lists
  (`S/agent_sidebar.rs:73-87`, which admits a path only when it is one of
  the listed `item.file_path`s). The agent computes that list with the same
  scan; it grants the listed files, never their home or workspace roots. A
  file grant matches one exact canonical path and never serves `ListDir`.
- **No special terminal-directory root (D13).** v6's last fallback root
  (`S/content/session.rs:764`) is `ShellData::terminal_cwd`, which for a
  local workspace is the workspace's start folder (`S/data.rs:322`,
  `:424-432`), not a live shell directory. That folder is already the
  first entry of the grant set, so Stage 8 adds nothing for it and serves
  every principal the same grant set.
- **Containment, checked on descriptors.** `F_GETPATH` is not used: for a
  hard-linked file it can return the other link's path, outside the root,
  and refuse a file v6 serves. Instead:
  1. Reject absolute, `..` and empty components. An empty `relative_path`
     means the root itself and is allowed for `ListDir` only.
  2. Canonicalise the root and `stat` it to get its `(dev, ino)`.
     Canonicalise the requested path `P` (this follows symlinks, as v6's
     canonical containment does, so symlinks that stay inside the root
     still work).
  3. Open `P`'s parent with `O_DIRECTORY | O_NOFOLLOW_ANY | O_CLOEXEC`.
     `O_NOFOLLOW_ANY` (in `libc` for Apple targets) fails if any component
     is a symlink. Use `O_SEARCH` for the parent and the ancestry walk so
     v6 reads through search-only directories continue to work. `P` is
     canonical, so a symlink found there was swapped
     in after step 2 and the open fails. Then open the leaf with
     `openat(parent, leaf, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)`
     (`O_DIRECTORY` for `ListDir`).
  4. Prove containment from the descriptors: starting at the parent
     descriptor, follow `openat(fd, "..")` up to `/` (at most 1024 steps),
     comparing each directory's `fstat` `(dev, ino)` with the root's. The
     path is inside the root only if one of them matches. (For the root
     itself, the root's own descriptor is compared.) This compares
     file identities, not path strings, so a root reached by different
     letter case on a case-insensitive volume, or through `/tmp`
     (`/private/tmp`), still matches.
  5. `fstat` the leaf. Refuse anything that is not a regular file (a
     directory for `ListDir`), so a FIFO or device never blocks the worker.

  A hard-linked file whose parent directory is inside a root is served,
  whatever its other names are. Bytes are read only from the leaf
  descriptor. `ListDir` lists from the opened directory descriptor
  (`fdopendir` on a duplicate, then `fstatat(fd, name,
  AT_SYMLINK_NOFOLLOW)` for each entry), never by path again. A second
  descriptor-relative lookup classifies a symlink's target as a directory
  or file for display. Opening the link still uses the containment check.
  Scoped image reads stream up to 64 MiB. Other read limits stay.
  A **file grant** is opened the same way. It matches when the leaf's
  `(dev, ino)` equals that of the grant's canonical path and the parent
  descriptor is the grant's parent directory.
  The same check applies to the legacy shapes, including those sent by
  older remote Macs. It only refuses paths that escaped through a race,
  and it never widens what the legacy shapes serve. Preserve the existing
  private-service-credential denial (`A/server/content_fd.rs`, `refuse_private`).
- **Reloads, as v6.** The client re-reads a file when it is opened again,
  never on a timer or a feed. `ReadFileRequest` gains `if_signature` (size
  and mtime), and the first `ReadFileChunk` carries `signature`. When the
  file still matches, the agent answers `unchanged` without streaming and
  the client keeps the shown document. This runs in every window and every
  workspace (§1.7). Visible local content uses the existing connection
  state to mark retained results stale when the agent disconnects.
  Stage 8 adds no file watcher and uses no `Repo.WatchCheckout` for this.
  Capable remote hosts support the same conditional read. An older
  remote host has no signature and is re-read on reopen.
- `ListDocuments(workspace_uid)` uses the plans viewer's filtering and
  title rules for the workspace's document roots. It scans each Markdown
  file through its first H1 and stops discovery when the caller leaves.
  Documents are then read with `ReadFile`. `ListProviderConfig` uses the
  same principals and returns the agent's existing provider grant inventory.
  The owner-only `EnsureGuidelines` accepts a workspace and a fixed kind
  and creates the default file if missing. A managed terminal launch can
  request creation of the workspace docs folder.
- The **folder picker** keeps today's shape: `ListDir` with an absolute root,
  directories only. The remote picker already sends
  `workspace_id = workspace-picker`. On a Stage 8 request the agent
  filters the results to directories. CATALOG-PRINCIPALS keeps it for
  the desktop shared bearer. It stays
  available to Stage 8 callers.
- **Legacy file reads end for Stage 8 callers.** A caller that sends
  `gitterm-stage8: v1` is refused the legacy `ReadFile` shape (absolute
  root) and the legacy file listing, with `use_workspace_shape`. Only the
  directory-only picker `ListDir` stays legacy for them. Callers without the
  header (older remote Macs) keep the legacy shapes. That is protocol
  compatibility, not a client fallback: a Stage 8 client sends the
  `workspace_uid` shape to hosts with `content_v1`, and the legacy shape
  only to remote hosts without it, omitting the Stage 8 header there. **Legacy ends** at the Stage 9 client
  floor, the same floor that ends D4's rolled-back-GPUI window. From then
  the agent refuses the legacy `ReadFile` shape for every caller. Stage 8's
  guard lists the legacy handlers so Stage 9 can delete them.
  At that floor, revisit containment of the document roots themselves.
  A workspace's `docs` or `.plans` directory link can currently resolve
  outside the workspace while the legacy reads are still supported.

### 2.3 Artifacts, editor and image preparation

These RPCs use the additive `Artifacts` service, which has its own request
size limit. The legacy agent service retains its existing limit.

- **`CreateArtifact { request_id, html, name_hint }`** writes `html` (at
  most 16 MB) to `<agent root>/artifacts/` (directory 0700, file 0600,
  agent-chosen name `<random>-<sanitised hint>.html`) and returns its
  absolute path. The client hands `file://<path>` to `cx.open_url` on the
  user's click. One path serves local and remote content: the viewer already
  holds the rendered document (W1, W2). With no rendered local page,
  the client opens the original URL after `ReadFile` admission confirms
  the path is in the grant set. A remote file still needs a loaded preview.
- **Artifact sweep**, on each create and at agent start: delete artifacts
  older than 24 h, then the oldest beyond 200. No timer.
- **`OpenInEditor { request_id, workspace_uid, root_id, relative_path, line }`**
  resolves the path as §2.2, builds the command with
  `editor::build_open_command` from `HostSettings.editor`, spawns it as an
  agent child and reports a non-zero exit inside the existing report window
  (`C/editor.rs:82-110`). The agent runs in the user's GUI launchd domain, so
  GUI editors open in the user's session. The launchd environment is the
  plist's (`BIN/install.rs:146-150`); slice 3 tests `code`, `zed` and
  `open -a` under it.
- **`PrepareImageStream`** accepts a declaration of the first-frame BGRA
  TGA size (up to 256 MiB) and media type, followed by chunks up to 256 KiB.
  It checks the declaration and admits one active preparation across the
  agent before reading the chunks. The client sends its decoded frame in
  place and uses the returned payload to decode the thumbnail in process.
  The agent runs the same `sips` arguments as v6 in a private 0700 scratch
  directory. `validate_images` checks the resulting payload before send.
  The previous 30 MiB unary `PrepareImage` remains for compatibility and
  the other RPC limits remain in place.

### 2.4 Logs and maintenance

- **Terminal logs.** When `HostSettings.terminal_log_mirroring_enabled` is
  on, the agent binds one loopback HTTP listener on an OS-assigned port and
  serves `/<token>/` (index) and `/<token>/s/<session_uid>` (one session).
  `token` is 32 random bytes per agent start, URL-safe base64. **The URL
  changes on every agent restart**, including each update, so a saved link
  stops working. An additive optional placement on terminal launch and
  attach declares main or bottom. A catalog terminal or task worker is listed
  only with explicit main placement. A session with no placement stays out.
  Titles use the task folder's name when present and the tab title otherwise.
  GPUI publishes placement and tab title over its owner connection in
  slice 5B. Other callers' placement is ignored. The index lists names
  only and encodes each session ID as a single URL path segment. A session
  request copies its retained bytes and replays them through a temporary
  terminal emulator on a blocking worker.
  Resize records are applied at their byte offsets. If the start was evicted,
  replay starts after the first line feed. If the first alternate-screen
  toggle leaves that screen, replay starts on it. If no toggle was retained,
  replay uses the session's tracked mode. Each page is capped at 2 MiB and
  the emulator uses the scrollback setting (10,000 lines by default). A
  notice appears when the byte ring, the history limit or the page cap drops
  older output. One render per session and two total can run at once. Eight
  more page requests may wait, then the listener returns 503. Turning off
  mirroring closes the listener and releases the extra buffer capacity
  immediately.
- **Capability URL hardening:**
  - The token path segment is decoded to 32 bytes and compared in constant
    time, reusing the phone pairing's `constant_time_eq`
    (`C/remote/phone/phones.rs:708-710`, made `pub(crate)` in a shared
    spot; no new dependency). A segment that does not decode to 32 bytes is a
    mismatch. A missing or
    wrong token and an unknown path all get the same empty `404`, so the
    listener does not reveal that it is a GitTerm server.
  - The `Host` header must be `127.0.0.1:<port>` or `localhost:<port>`
    for the bound port; anything else gets `404`. That blocks DNS-rebinding
    pages.
  - `GET` only (`HEAD` as `GET` without a body); other methods get `405`.
    No CORS headers are sent and `OPTIONS` is not answered, so other
    origins cannot read responses.
  - Every response carries `Referrer-Policy: no-referrer`,
    `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` and
    `Content-Security-Policy: default-src 'none'`, plus one
    `style-src 'sha256-…'` and one `script-src 'sha256-…'` for the page's
    fixed stylesheet and fixed script (no `unsafe-inline`). That keeps v6's
    Copy All, Search and Refresh (`C/log_server.rs:377-431`); the inline
    `onclick`/`onkeyup` attributes become `addEventListener` calls in the
    fixed script, and nothing is interpolated into the script or style.
    Session names and terminal output are HTML-escaped and shown as text
    inside `<pre>`.
  - The token never reaches agent logs: request logging writes the path as
    `/<redacted>/…`, errors name the session UID only, and `OpenTerminalLogs`
    receipts are not logged.
- **`OpenTerminalLogs {}`** returns the capability URL. GPUI shows it as an
  **Open terminal logs** action beside the Mirror toggle.
- **README.** Slice 3 rewrites `README.md:41` (the "HTTP Log Server
  (localhost:33030-34029, optional)" feature heading and its bullets) and
  `README.md:145` (the "log server uses ports 33030-34029" sentence): logs
  are opened from **Open terminal logs**, served by the agent on a port the
  OS picks, behind a link that changes on every agent restart.
- **Agent logs.** At start, set append mode on launchd's inherited stdout
  and stderr. At start and on the existing hourly tick, copy each log over
  20 MB to a temporary file, sync it, publish it as `.1`, then truncate the
  open log. Children and grandchildren keep writing to the same inode.
  Lines appended during rotation are copied to `.1` in up to five short
  passes, then the log is truncated even if a child is still writing, so a
  busy log cannot grow without limit. An append can still race the final
  size check and truncate. A full disk
  leaves the active log intact and reports once per incident. The first
  occurrence of a diagnostic is written immediately. The existing minute
  reaper writes repeat counts in first-seen order. New lines are written
  through when the repeat table is full.
- **Turn snapshots.** The agent's existing hourly maintenance worker sweeps
  the desktop snapshot folder with 14 days of retention. It also sweeps
  once after startup when the agent root has no completion timestamp or the
  timestamp is over 24 hours old. Both sweeps run off the serving runtime
  and write the timestamp after success. GPUI drops its startup and hourly
  sweep requests. Claude and ACP close hooks clean up the closed chat,
  including a close over the shared host connection. GPUI can request cleanup
  for a saved chat without a live recorder. It also requests cleanup when
  the catalog saves a workspace as Done, including saved chats with no pane.
  Stopping a task does not clean up snapshots. The agent's snapshot sites
  are `A/local_host/acp.rs`, `src/turn_snapshots.rs`, `A/repo_feed/reads.rs`,
  `A/server/maintenance.rs`, and `A/task_host/snapshot_maintenance.rs` (D10).
- **Show agent log** in the lifecycle panel hands `file://<agent root>/agent.stderr.log`
  to the platform opener. That works while the agent is down, which is when
  it is needed. GPUI never reads the file.

### 2.5 Lifecycle

- **`Lifecycle.Watch {}`** streams a snapshot, then a whole new snapshot on
  every change (it is small, under 1 KB):
  `{agent_version, protocol, capabilities, root, endpoint, state, activity,
  pending_update, last_update, last_error}`.
  - `state`: `ready`, `update_pending`, `draining`, `activating`,
    `starting`, `restoring`.
  - `activity`: `{chats_busy, chats_awaiting_input, workers, runs,
    delegations_open, terminals}`, maintained as counters (§4.1).
    `terminals` counts live agent PTY sessions, bottom terminals included.
  - `pending_update`: `{to_version, policy, blocked_by}`. `blocked_by`
    lists every non-zero activity counter, terminals included.
  - `last_error` includes `package_failed_before{sha256}` (§3.4).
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
| `ReadFile` / `ListDir`, legacy shapes, caller without `gitterm-stage8: v1` (older remote Macs included) | as v6, with the descriptor check | as v6 (CATALOG-PRINCIPALS: not narrowed), with the descriptor check | no | no |
| Legacy `ReadFile` and file listing, caller sending `gitterm-stage8: v1` | refused (`use_workspace_shape`) | refused | no | no |
| Directory-only picker `ListDir`, absolute root | yes | yes | no | no |
| `ListDocuments` | yes | yes | no | no |
| `CreateArtifact` | yes | no (artifacts are written by the agent on the Mac that opens them) | no | no |
| `OpenInEditor` | yes | no (v6 has no remote editor, `S/content/actions.rs:135`) | no | no |
| `PrepareImage` | yes | yes (a laptop composing to a mini chat prepares on its own local agent in practice; the host does not refuse) | no | no |
| `OpenTerminalLogs` | yes | no | no | no |
| `Lifecycle.Watch` | full | `agent_version`, `protocol`, `capabilities`, `state` only (as `Hosts.Watch` shows) | only through the phone status API: `ready` and a fixed `reason` code | no |
| `Lifecycle.Watch` on loopback with a legacy owner bearer | full only when the owner and shared bearer tokens differ | shared projection when the tokens match | no | no |
| `Lifecycle.Watch` with connection relay metadata | refused | refused | no | no |
| `RequestUpdate`, `CancelUpdate`, rollback, repair | yes | no | no | no |
| Preview child agent (§3.6) | yes | no | no | no |

Tests exercise each row with the local owner, the shared bearer over
loopback and over remote transport, a phone grant and an MCP token, plus an
unrelated canonical root, a symlink escape, a `..` path, a file swapped for a
symlink between check and open, a hard link, and a checkout of another host
or workspace.
`AgentHealth.capabilities` is a subset of Handshake capabilities. It
contains the stable endpoint capabilities and omits per-principal and
store/identity diagnostics.
The terminal-log URL is tested without the token, with another start's
token, with a token one byte off, with a foreign `Host` header, with `POST`
and `OPTIONS`, and from a non-loopback address.

### 2.7 What stays in the client

Clipboard (`S/content/actions.rs:269-284`), native dialogs (the two
`prompt_for_paths` calls at `S/lib.rs:1334` and `S/work_sidebar.rs:3994`,
whose chosen path goes to the agent as a request), rendering (markdown, HTML,
Excalidraw and file pages from bytes the agent streamed), input, thumbnails
decoded in-process, and handing an authorized URL or file path to the
platform on an explicit click (`cx.open_url`). Plus the OS activation call of
D1, Preview's compatibility spawn of exactly two argument vectors until a
Stage 8 agent is installed (§3.6). Client-file exceptions are
`gpui.stderr.log` (D9), the Safe Mode launch marker (W7), the automatic
startup restart marker (W11), and the compatibility files listed in the
slice 6 guard.

**Save dialogs.** GPUI has no save or export dialog today (no
`prompt_for_new_path` anywhere). The master plan's per-gesture save grant is
therefore not built in Stage 8 (D7). The guard makes any future export go
through the agent.

## 3. Lifecycle

### 3.1 Who installs and updates the agent

- **First install and the Stage 8 transition: the owner-run installer.**
  `scripts/install-gpui.sh` gains one step after the bundle commit:
  `"$CURRENT/Contents/MacOS/gitterm-v6-agent" update --package "$CURRENT"`.
  - No agent installed: run the existing `install` (X1). There is nothing
    to roll back to.
  - **The Stage 8 transition** (an installed agent predating the
    Stage 8 update RPCs): the `update` command, running from the new bundle,
    acts as the running agent of §3.4. It does everything before the drain
    itself: package checks, the copy to `.next`, the checks on `.next` and
    the self-check (`update` is the side that connects to the candidate).
    A candidate that fails any of these, including one that exits before
    its main logic, is refused **before `bootout`**: the old agent keeps
    running untouched, the hash is recorded as failed, and the script
    exits non-zero. It then prints what is running, from the old agent's
    `Handshake.task_activity` and its terminal count, and requires
    `--restart-agent` when work is busy or any terminal is live. Without
    it, the GPUI install completes, the agent stays as it is, and the
    script says how to finish. A plain repeat reuses the same staged
    receipt after an explicit retry of a previously failed package.
    With `--restart-agent` (or when idle), the installer
    installs the permanent guard from the self-checked bundle binary.
    It stages the old and new executable and plist pair and arms the
    guard before committing activation (§3.4). The guard remains
    available if the installer dies before its next kick, even when
    the agent job was already unloaded. The guard's bootout ends the old
    agent through its existing SIGTERM shutdown. The guard starts the candidate
    and restores the old pair if the candidate fails to reach `done`.
    `--rollback-agent` works across the transition until `done`. The
    script waits for the receipt and prints its final state.
  - **`install` with an existing agent.** Today's GPUI
    (`S/agent_lifecycle.rs`) runs its newer bundle's `install` itself.
    The new command uses the same receipt, update lock and supervised
    guard and arms it before activation. It refuses an unfinished receipt
    and a failed package hash
    unless the owner explicitly asks to retry the hash. Only the guard
    replaces the live pair, and the install command never writes
    `.prev` itself. First install still uses the direct path.
  - An agent with the Stage 8 update RPCs: send `RequestUpdate { when_idle }` with the
    automatic `request_id` (§2.1) and the installation recorded (§3.4), or
    `{ now }` with `--restart-agent`. The script then waits up to two
    minutes for the receipt and prints its final state: `done <version>`,
    `rolled_back` with the error, `failed` with the error, or still
    pending with `blocked_by`. The installer exits 0 on `done` and 3
    when the agent still needs a restart.
  - **Exit status.** Whenever the agent step ends in `failed`,
    `rolled_back` or a refused package, the script exits non-zero, even
    though the GPUI bundle installed. Its last line says the GPUI install
    succeeded and the agent update did not.
  - A package whose hash is recorded as failed (§3.4) is refused for the
    automatic request; the script prints the earlier error. Only
    `--retry-failed-package` sends an explicit retry.
  - The script still quits the installed GPUI first (Stage 3 branch) and
    still quits and retires Iced (ICED-RETIRE-SCOPE). Plain
    `gitterm-v6-agent install` still never quits Iced.
- **Later updates: the running agent updates itself** on a local-owner
  `RequestUpdate`, from the verified package of its own installation (§3.4).
- **GPUI requests, never installs.** When GPUI's own build version is newer
  than `Handshake.agent_version` and the agent serves the Stage 8 update RPCs, GPUI sends
  `RequestUpdate { when_idle }` once per connection, with the automatic
  `request_id`. The agent refuses it with `package_failed_before` when that
  package hash already failed, and GPUI then shows "Update to <v> failed
  earlier" with **Show agent log**, never re-sending it. "Idle" is the
  agent's own counters, **terminals included**. Task publication, checkout
  cleanup, worktree actions and worker recovery also hold the idle gate.
  While any agent PTY session is live, the automatic update waits and the panel says so
  ("Update to <v> waits for 12 terminals"). That keeps v6's rule that the
  agent restarts only right after an install the user ran, or when the
  user asks. The **Update now** button sends `{ now }`, which is the
  explicit approval to restart terminals.
  GPUI uses the companion agent's build version and fingerprints its binary
  once per launch. It sends requests only from the recorded installation.
  When the running agent predates the update RPCs, the installer must
  finish the transition. GPUI offers to copy the bundle's `update --package`
  command.
- **The mini and other remote hosts** keep their own supervisor and deploy
  recipe. GPUI shows "Update the agent on <host>" from `Hosts.Watch` and
  offers no remote action.
- **Release rule: one Mac first.** Run `scripts/check-stage8-release.sh`
  on macOS with a disposable pre-Stage 8 agent binary. The laptop installs
  first, and the second Mac installs it only after the first
  Mac's installer printed `done <version>` for the same package hash, or
  its Settings panel shows `last_update` done. A failed or rolled-back
  first update stops the release there. The rule is written into the
  install section of `README.md` and into the mini deploy recipe by
  slice 4. It is a release procedure, not code: neither agent updates the
  other (MACS-EDIT-EACH-OTHER gives no remote lifecycle action).
- **Preview and isolated launches** (`GITTERM_V6_CONFIG_DIR` or
  `GITTERM_V6_AGENT_CONFIG_DIR` set) never touch the user's service, as
  today (`S/task_host.rs:700-709`).

### 3.2 Health projection

One `Lifecycle.Watch` subscription per installation, held by a single
`AgentHealth` entity in GPUI. The Settings panel and the startup offer
observe that entity. While connected, GPUI runs no timer and no probe for
lifecycle. An older agent without `Lifecycle` is handshaken once per
connection. The existing local-owner transport reports when HTTP/2 drops
the proven socket. The app names its Stage 4 stores in the handshake and
stops reconnecting until relaunch if the agent refuses its client floor.

When the connection fails, GPUI classifies the failure once per attempt:

| State | How it is known | GPUI shows | Action |
|---|---|---|---|
| Not installed | No token file or no LaunchAgent plist for the pinned root | "The GitTerm agent isn't installed on this Mac. Paste this command in Terminal." | **Copy install command** (clipboard). A fresh Mac needs Terminal for this step |
| Stopped | Plist present and valid (§3.3); `launchctl print` says not loaded, or loaded and not crash-looping; connection refused or timed out | "The agent isn't running." | **Start agent** (D1). Single-flight per endpoint and root |
| Update failed / crash-looping | `launchctl print` says loaded, not running, with a non-zero `last exit code` and more than one run since load | "The agent keeps failing to start (update failed)." with the last exit code | **Show agent log**, **Copy rollback command** |
| Changed launchd file | The plist is a symlink or does not match (§3.3) | "The agent's launchd file has been changed. Run the installer to repair it." | **Show agent log**, **Copy install command** |
| Starting after Start agent | Activation requested within the last 15 s | "Starting the agent…" | none |
| Authentication failure | Transport answers; token refused | "This Mac's agent token doesn't match. Run the installer to repair it." | **Copy install command** |
| Incompatible: agent older | Protocol lower, capability missing or GPUI is running outside the recorded installation | "Update the agent to use this version of GitTerm." when GPUI can request the update. Otherwise, "The agent update is waiting for open work to finish. Run the installer again when you are ready." | **Update agent** (**Update now** in Safe Mode) when available on the recorded installation. Otherwise **Copy install command**, **Copy command that ends open terminals** |
| Incompatible: app older | Agent refuses the client floor | "This GitTerm is older than its agent. Update GitTerm." | none |
| Update pending | `Lifecycle.Watch.state` | "Update to <v> waits for 2 workers and 1 busy chat." | **Update now**, **Cancel** |
| Draining | `Lifecycle.Watch.state` | "Preparing to restart the agent…" | **Cancel**, subject to the activation boundary |
| Activating / starting / restoring | Update receipt; health projection when connected | "Installing the agent update…", "Starting the updated agent…" or "Restoring the previous agent…", respectively | none |
| Guard unavailable before drain | Typed update error from the serving agent or installer | "The update guard could not run. The agent update did not start." with the reason | **Show update guard log**, **Copy install command** |
| Guard unavailable during startup | Unfinished startup and the guard was disabled after acknowledging the arm | "The update guard is unavailable. Re-enable it in Login Items to recover the agent." | **Show update guard log**, **Copy install command** |
| Restore failed after five attempts | `failed` receipt with the restore error; the agent reports it if serving | "The previous agent could not be restored. Run the installer to repair it." with the reason | **Show update guard log**, **Copy install command** |
| Ready | Stream connected | Version and activity in Settings. If the remote listener is waiting, "Remote access is waiting for this Mac's network address (<address>)." | none |

Reconnect while down uses backoff (1, 2, 4 … 30 s), on the shared runtime,
plus an immediate attempt after **Start agent** or any user action that
needs the agent. Two GPUI windows or two clients starting together both send
the same `kickstart`; launchd starts the job once.

Startup retries a typed agent-unavailable outcome at 1, 2, 4 seconds up to
15 seconds. The startup windows show "Waiting for the GitTerm agent" and
"GitTerm will open by itself when the agent is ready." with the agent's
message underneath. Moving workspaces and Moving settings label actual
move attempts or failures. The retry makes no trust or last-saved decision.
A successful automatic restart spends the retry for the launch chain.
The app writes a 0-byte marker (W11) before restarting. GPUI's macOS restart
uses `open --args` to pass the launch's UUID, and the next launch consumes
the matching file. The path comes from `confstr(_CS_DARWIN_USER_TEMP_DIR)`,
independent of the restarted app's environment. A spent flag follows
subsequent restarts of that launch chain.

Automatic catalog detection also waits when the default installation has
both the LaunchAgent plist and the agent token. That path checks the catalog
without activating it and offers **Open Preview**. An inactive catalog or
another refusal after the wait opens Preview. If the owner chooses Preview
while a retry is preparing Live, Preview mounts after the preparation has
released its Live lease.

If a specific network address has not appeared at startup, the agent
binds loopback and serves locally. It retries the configured remote
address from 1 second up to 30 seconds, including during repair-only
startup. A candidate may commit with the local listener bound. Other
startup bind errors remain fatal. A later non-address bind error is reported
and retried at 30 seconds. An update drain pauses the network retry, which
resumes if a failed drain reopens admission. If a bound address later disappears, the listener
keeps its original socket while the OS controls reachability. The agent
does not rebind it. A listener that actually ends still ends the serving
loop as before.

**Agent-down behaviour of views.** Read-only views keep their last
acknowledged content, marked stale. Content loads, **Open in browser**,
**Open in editor**, image attach and **Open terminal logs** are disabled
with the status above. The selected file checks its signature when its
owning link recovers. Other tabs check when shown. Revalidation only
replaces the read-only preview and leaves any editor buffer alone.
The readiness projection ignores activity counters. Across 70 panes
and a 10,000-event chat, a chat or terminal event adds no Viewer work.
A real link change updates the visible Viewer and any visible terminal
logs control whose availability changed. The Viewer reads one file on
recovery using the existing connection and signature.
An action clicked while the agent is down is not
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
are constants for the default root. Nothing else in GPUI may spawn, except
Preview's compatibility spawn (§3.6). The guard allowlists that file and
checks the program literal.

**Bounds on the module:**

- **Argument set.** The only argument vectors are `["print", service]`,
  `["bootstrap", domain, plist]` and `["kickstart", service]`. No `bootout`,
  no `kickstart -k`, no `kill`, `enable` or `submit`. The module builds them
  from a closed enum, and the slice 6 guard checks the file's string
  literals against that set (a planted `"bootout"` or `"-k"` fails it).
- **Environment.** `env_clear()` before spawn; launchctl needs no variable.
  stdin is null, stdout and stderr are captured and capped at 64 KB.
- **Off the UI thread, with a timeout.** Each call runs on the background
  executor with a 5 s deadline. On timeout the child is killed and reaped
  and the state is "Start failed: launchctl did not answer". The UI thread
  only receives the result.
- **Home from the account.** The plist path uses the account's home
  directory from `getpwuid_r(getuid())`, never `$HOME` or
  `dirs::home_dir()` (which reads `$HOME` first; v6 does today,
  `agent_lifecycle.rs:65`).
- **Plist checks before `bootstrap`.** `symlink_metadata` must show a
  regular file, not a symlink, owned by the user and not group- or
  world-writable. Parsed with the `plist` crate (a root dependency,
  `Cargo.toml:37`, already in `gpui/Cargo.lock`; slice 5 adds it to the
  shell crate), its `Label` must equal the constant and its
  `ProgramArguments` must equal what `install` writes
  (`BIN/install.rs:123-131`: exactly `[<account home>/.local/bin/gitterm-v6-agent,
  "serve"]`). Any difference shows the
  update-failed state with "The agent's launchd file has been changed. Run
  the installer to repair it." and never bootstraps.
- **Crash loop is not "stopped".** `print` output is parsed for `state`,
  `runs` and `last exit code`. A loaded job that is not running, with a
  non-zero last exit code and more than one run, shows the update-failed
  state of §3.2 with **Show agent log**, not **Start agent**. A
  `kickstart` would only add another failed run.

It never installs, never writes the plist and never starts the agent for a
nondefault or isolated root. A custom root shows "Start the agent for
<root> with its supervisor."

### 3.4 Update, repair and rollback in the agent

The installer records the installation in `config.json` as `package_path`
(the GPUI bundle it installed from, `~/Applications/GitTerm GPUI.app` by
default). That is the only package the agent accepts.

**Package verification** (D3), all in the agent, off the executor (for
the transition, in the installer's `update` process, §3.1). The binary
that is verified is the copy that will run:

1. Check the package: `/usr/bin/codesign --verify --deep --strict
   <package>` succeeds, the bundle identifier is `com.cree8.gitterm.gpui`,
   and the bundle and its agent binary are owned by the agent's user and
   not group- or world-writable. Record the SHA-256 of the package's agent
   binary. If the installed agent is certificate-signed, the packaged
   agent must satisfy its designated requirement. An unreadable signing
   requirement refuses the update. An ad hoc installation uses the existing
   integrity checks.
2. Copy that binary to `~/.local/bin/gitterm-v6-agent.next` (0755,
   `create_new` after removing any old `.next`), fsync, and require its
   SHA-256 to equal step 1's.
3. Run the checks **on `.next`**: `codesign --verify --strict` on the
   binary's own embedded signature and the installed agent's designated
   requirement when applicable; `.next --version` is newer (update) or
   equal (repair); `.next --store-support` names every active store
   receipt in the agent root (Stage 3, 4 and 6 handoffs). Each run has a
   10 s timeout and a cleared environment.
4. **Self-check** (below).

A failed check is a typed `last_error` and records the package hash as
failed (below). A failure before committing a swap writes an already
finalized receipt so the guard leaves the existing job alone.

**Self-check of `.next`, before any drain.** The agent runs
`.next selfcheck --root <agent root> --token-file <token>` with stdin
null, a cleared environment plus `HOME` from the account, and a 20 s
deadline. The candidate binds a loopback listener on port 0 and prints the
port, opens every store **read-only** without taking the agent's state lock
(`TaskStore::load_read_only` and its equivalents), and serves only
`Handshake`. The running agent connects with the token, requires the
expected `agent_version`, protocol and store support, then closes; the
candidate exits 0. Any other outcome (early exit, timeout, wrong version,
refused store) fails the update with the candidate's last 4 KB of stderr.
A candidate that exits before its main logic never reaches activation.

**Failed packages are not retried automatically.** A verification or
self-check failure, a restore from `starting`, and an explicit rollback
record the package hash in `<agent root>/.agent-update-failed.json`.
Entries are `{request_id, sha256, from, to, error, at}`, up to 20,
atomically rewritten under the update lock, with the append keyed on
`request_id`. An automatic request (§2.1) for a recorded hash returns
`package_failed_before` and the earlier error. **Retry update** or the
installer's `--retry-failed-package` starts a fresh receipt even if it
reuses the request ID of a finalized failure or rollback. Clear
finalization and use a fresh arm nonce to key the guard's attempt counts.

**Receipt and lock.** One receipt, `<agent root>/.agent-update.json`,
records `request_id`, kind (`update`, `transition` or `rollback`), from
and to versions, package, package hash (`sha256`), staged executable
identity, `prev_sha256`, `prev_plist_sha256`, `candidate_plist_sha256`,
policy, state, deadline seconds, last error, restore origin,
the nonce of the arm that committed `activating` or `restoring`,
and end-state finalization. The
per-state `guard_attempts` counter lives in a separate guard-only file
keyed to the receipt and state. Receipts are atomically replaced under
the update lock. The guard uses receipt hashes and states to reconcile
files at fixed paths derived from the account home (`getpwuid_r(getuid())`).
The guard refuses custom and Preview roots.

The lock is a separate `<agent root>/.agent-update.lock` file (0600,
created once and opened if present). It is never renamed or deleted.
Acting on a receipt requires an exclusive flock, followed by a re-read
by path. The guard releases the lock before waiting on launchd or another
process. The candidate bounds its startup lock wait to 10 s. A retry
with the same `request_id` resumes the receipt. A different request
while one is in flight gets the active receipt, except that an existing
installation invoked through `install` refuses an unfinished receipt.
`CancelUpdate` is refused from `activating` on.

**The permanent guard job.** Install `<agent label>.update-guard` in
`~/Library/LaunchAgents` with `RunAtLoad: true` and
`KeepAlive: {SuccessfulExit: false}`. Its constant program is
`~/.local/bin/gitterm-v6-agent-guard update-guard`. It logs to its own
file. A login with no unfinished receipt and no valid arm makes the
guard exit zero without touching the agent's job. The plist stays installed
between updates to avoid adding a background item for each update. If
an uninstall path removes the agent job, it removes the guard as well.

The serving agent refreshes the separate guard executable from its own
running image while there is no receipt from `activating` through
`restoring`. It checks mapped executable identity first and skips the
copy if the hash already matches. The transition uses the self-checked
bundle executable instead. Write the guard executable to a temporary
file, sync and rename. Bootstrap the guard if absent and verify it is loaded.

**Arming the guard.** The serving agent and installer arm before
committing `activating`. Explicit rollback and `rollback --before-done`
arm before committing `restoring`. A guard progressing an existing
receipt uses the arm already recorded in it.

1. Under the update lock, reject another live activator's arm and
   atomically write and sync `<agent root>/.agent-update-arm.json` with
   a fresh nonce, the activator's PID and its start time, from
   `proc_pidinfo`. A finalized receipt permits a new arm.
2. Release the lock, kick the guard and allow up to 30 s for the
   acknowledgement. Before each repeated kick, rewrite and sync the same
   arm under the lock after verifying ownership. The acknowledgement
   contains the nonce and guard PID, and is accepted only if the PID
   matches the running guard in `launchctl print`. Failure reports
   `guard_unavailable` before drain or a swap.
3. Register a kqueue `NOTE_EXIT` watch for the activator, then confirm its
   start time using `proc_pidinfo`. A missing process during registration
   or a mismatched start time counts as exited. Write the acknowledgement
   to the guard's own file only after this check. Stay alive and check the
   receipt every 500 ms while waiting for the exit event or receipt change.
   No lock is held during the wait, and the guard has no arm timeout.
   Check for an unacknowledged arm during the `starting` wait and at
   finalization too, so a transition rollback or a subsequent update
   can arm while the guard is already running.
4. On activator exit or PID mismatch, re-read the receipt under lock.
   Resume any committed activation, restore or unfinished finalization.
   Without committed work, clear the dead arm and exit zero. Check the
   nonce under lock before removing an arm, including on cancellation,
   failure or finalization. If a newer arm is present, leave it in place
   and evaluate it before going idle. A guard crash while armed is a
   nonzero exit and launchd restarts it to re-read the arm and receipt.

**Staging and drain.**

1. `staged` follows the package verification and self-check. Generate
   the proposed plist with `.next launchd-plist --root <agent root>`
   (10 s timeout, cleared environment, 64 KB output cap).
2. `update_pending` serves normally. `when_idle` waits until every
   activity counter is zero, including terminals. `now` explicitly
   approves interrupting terminals.
3. Before draining, re-hash the package binary and `.next`. If the
   package changed, stage the new hash under a new receipt. If the
   staged bytes changed, fail. Arm as the last step before drain, once
   the idle gate, checks and any installer prompt are complete. A pending
   idle update holds no arm. The activator sets a deadline of the drain
   deadline plus a bounded margin to commit `activating`; if it expires,
   fail the update and remove the arm under the lock.
4. `draining` refuses new launches, chats and worker starts with
   "Agent updating". Use Stage 5's orderly shutdown and eight-second
   interruption deadline. Workers become **Interrupted · agent
   restarted**, terminal panes say "agent restarted", and chats
   reattach or resume. Wait for in-flight task publish, checkout
   cleanup, worktree actions, recovery jobs, worker exits not yet
   committed, and runs whose tasks panicked. The health counters
   alone do not prove quiescence. The transition skips this drain
   and relies on the old binary's SIGTERM shutdown.
5. Before writing `activating`, prepare and hash-check `.next`,
   `.prev`, `.plist.next` and `.plist.prev` inputs. Fully sync each file
   (`F_FULLFSYNC`) and then its directory. Keep plist sidecars and plist
   temporary files in the agent root. Stage the old pair separately
   from the retained rollback pair. The guard alone publishes the
   retained `~/.local/bin/gitterm-v6-agent.prev` and its plist from the old
   inputs when finalizing a successful unequal-hash update. An equal-hash
   repair uses the currently installed plist for restore and keeps the
   older retained pair and its recorded hashes. Its old executable hash
   is the candidate hash.
   Under the lock, the activator re-reads the receipt and its arm,
   commits `activating` with the acknowledged nonce and kicks the guard.
   A live activator repeats the kick every few seconds until booted out.
   The guard can act on the committed receipt even if no post-commit
   kick occurs.

**The guard's state machine.** Only the guard replaces the installed
executable and plist or changes the agent launchd job during an update,
repair or rollback. Every step operates on fixed paths. Each new state
is synced before its actions. The guard re-enters at the persisted state
after a crash or login. In `staged`, `update_pending`, `draining` and
after finalization, it acknowledges and waits on a valid arm, or exits
zero if there is none.

- **`activating`:** boot out the agent and wait for `launchctl print`
  to report it absent. Bootout's exit status is insufficient to judge
  completion. Allow at least 30 s for absence. For both files, verify
  the source hash, copy to a temporary file, sync, rename, and verify
  the result. Skip a destination that already matches. Sidecars stay
  intact until finalization. If a staged source fails its hash check,
  move to `restoring` under the lock with origin `activating`. Once
  both files match, write `starting`. Check launchd again immediately
  before bootstrap and boot out and wait for absence again if the job
  was loaded in the meantime.
- **`starting`:** make sure the candidate job is loaded. Bootstrap
  failure transitions to restore. The staged plist carries a generation
  in its environment and the receipt records it. The guard checks that
  value in launchd's loaded definition after a restart, and the candidate
  checks its own environment before committing `done`. This closes the
  interruption between writing `starting` and the final bootout if a
  launcher loaded the old definition during activation. Wait for any receipt state change
  with a fresh awake-time deadline for each guard start. The default
  is 90 s until the measured deadline is set to at least three times
  the slower restart and store-open time (§5 slice 0).
  `std::time::Instant` uses `CLOCK_UPTIME_RAW` on macOS, so sleep does
  not spend the deadline. At the deadline or the start limit, try the
  lock non-blocking for 5 s. If unavailable, boot out the agent first
  to release a hung candidate's flock, then acquire the lock. Re-read
  the receipt under lock. If it says `done`, ensure the job is loaded
  and finish. Otherwise write `restoring` with origin `starting`.
- **`restoring`:** boot out and wait for absence before taking the
  lock. Re-read the receipt. If the candidate committed `done` in the
  race, bootstrap that pair and finish. Otherwise restore both old
  files by checked copies with the same durability and ordering as
  activation. The synced and hash-checked backup is the restore source,
  including during the transition. The guard's executable is never
  used for restore. An equal-hash repair restores only the prior plist
  and ends `failed`, preserving the older backup pair. Record the
  package as failed for origin `starting` or explicit rollback.
  Origin `activating` produces `rolled_back: candidate_never_ran`
  and does not record the hash. Write the end state and release the lock.
  Check for a loaded job again immediately before bootstrap, booting it
  out and waiting for absence if needed.
- **`done`, `rolled_back`, `failed`:** finish the job once by
  ensuring it is loaded, publishing the retained backup for a successful
  unequal-hash update, cleaning temporary staging files and durably marking
  finalization. If a crash interrupts
  finalization, resume it; a finalized receipt never starts or stops a job.

**Guard errors.** Errors are logged once per state and attempt. A nonzero
exit lets launchd restart the guard with its throttle. Count starts per
state, including `starting`, independently of a candidate holding the
receipt lock. After five attempts in `activating` or starts in
`starting`, move to `restoring` under the lock and re-read as described
above. After five failed restore attempts, write `failed` and attempt
to bootstrap the pair on disk. After five failed attempts to finish a
`done` receipt, the guard logs the error, marks it finalized and exits
successfully so a later update can proceed. R17 permits two outcomes that require
owner action: the owner disables the guard after it acknowledges the arm while
  a bad candidate is starting, or restoration fails five times. §3.2
shows the reason and repair actions for both.

**Serving and running-image identity.**

- In `activating` and `restoring`, a Stage 8 agent admits no request.
  It installs no candidate files, makes sure the guard is loaded,
  repeats the kick every few seconds and waits to be booted out.
  If the guard cannot be loaded within 30 s, a process whose hash is
  `prev_sha256` serves and reports the problem. If kicks succeed but
  neither the receipt nor the attempts counter changes for 60 awake
  seconds, the previous process also serves and reports the stall. The
  candidate keeps waiting. The old transition agent predates the receipt
  and serves until the guard boots it out.
- Only the process whose own hash equals `sha256` may commit `done`,
  and only after taking the update lock and re-reading `starting`.
  It binds and verifies store support and access before committing
  `done` with `last_update`. Request admission and one-way store
  activation occur only after the commit. If a restore exhausts its
  attempts and leaves the candidate installed, that process can serve
  from `failed` without one-way store activation and reports failure.
  Preserve the repair-only image hash across later receipts until a
  candidate commits `done`, including if the next repair fails to stage.
  A stale candidate from a different executable cannot serve after
  rollback. An equal-hash repair is distinguished by its receipt and
  plist, not by the executable hash.
- To identify its own image when needed, query
  `proc_pidinfo(getpid(), PROC_PIDREGIONPATHINFO, mach_header_address)`
  for the mapped executable's device and inode (`vst_dev`, `vst_ino`).
  Use the Darwin declarations from `<sys/proc_info.h>` for the flavor
  and region struct. Compare with `fstat` of the opened
  `current_exe()` descriptor. If they differ, the path no longer
  names the running image, so the process cannot report a matching
  hash or refresh the guard. If they match, SHA-256 that descriptor
  once using the agent's existing `ring` digest implementation.

**Repair and rollback.** An equal-version `RequestUpdate` repeats the
verification and self-check, and repairs the plist and token permissions
through the shared install rules. The guard is the sole writer of the
installed pair. A broken installation whose agent cannot start is
repaired by the installer using the same receipt and guard.

An explicit `~/.local/bin/gitterm-v6-agent.prev rollback` (also invoked
by `install-gpui.sh --rollback-agent`) verifies `.prev --store-support`
against the active store receipts. It refuses if the executable already
equals `.prev`. After arming, re-read under the update lock and write a
receipt of kind `rollback` in `restoring` with the acknowledged nonce,
then kick the guard. An explicit rollback
records the rejected package hash as `rolled_back_by_owner`, keyed on
the request ID. Stage 8 transition rollback uses the installer's bundle
`rollback --before-done`, since the old binary lacks these commands.
It takes the same path into `restoring` only before the candidate
commits `done`; until then the candidate has made no one-way store
change. After `done` it is refused. GPUI rollback remains available
(D4).

#### Slice 4 receipt and recovery audit

`O` and `C` are the complete old and candidate pairs. A partial pair
can exist during a rename sequence; both verified input pairs survive
until finalization. The interruption test covers each durable write,
rename, bootout and bootstrap in activation and restore. It separately
kills the guard and models power loss with both login start orders,
using a good candidate, an exiting candidate and a candidate that hangs
holding the receipt lock. Each recoverable case must converge to a
serving agent, matching pair and `done` or `rolled_back`.

| Durable point | What is on disk and loaded | Same-session interruption or cold login | Coverage |
|---|---|---|---|
| Verification, `staged`, `update_pending` | Installed `O`; staged bytes might be incomplete | The old installation is undisturbed. The serving agent resumes from the verified receipt. | `staged_copy_is_verified`, `selfcheck_refuses_bad_candidate`, `update_receipt_resumes` |
| Arm write, kick or acknowledgement before committing a swap | Installed `O`; the current job is undisturbed | An exited activator leaves no committed swap. The guard discards its arm once it detects the dead or reused PID. A job that entered repair already unloaded is still in its pre-repair state. | Installer interruption before activation, loaded and unloaded; reused PID; cancel while armed |
| `draining`, including each backup write | Installed `O`; live guard acknowledged; backups might be incomplete | The old job and its restart path are intact; the old agent resumes and recovers interrupted work before activation. A killed guard is relaunched and re-reads the arm. | `update_now_interrupts_once`, live-attempt restart fixture, guard killed while armed |
| `activating` written, first post-commit kick pending | Installed `O`; both input pairs durable; old job may already be unloaded | The armed guard reads the receipt on its next check or on activator exit. Launchd restarts a killed guard. Recovery starts during this login even with no running old agent. | Installer interruption between activation commit and first guard action, loaded and unloaded; real-launchd handoff |
| Explicit `restoring` written, first post-commit kick pending | Installed pair may be unloaded; the restore pair is durable | The acknowledged guard picks up `restoring` on the receipt check or activator exit. | Both rollback commands interrupted between arm, receipt commit and first guard action |
| `activating`, guard after bootout or either rename | Job absent; `O`, partial pair or `C` installed | Launchd restarts the interrupted guard. It verifies and replays the copies; at login a Stage 8 agent waits and kicks the guard. | Guard interruption matrix and real-launchd bootout interruption |
| `starting` before or after bootstrap | `C`; job may be absent, starting or hung, or still have the old definition | The guard verifies the loaded generation before waiting. It replaces a stale job definition and restores after failure or timeout, booting out a hung lock holder. | Guard interruption matrix, stale loaded plist on re-entry and cold-login run |
| `starting`, deadline races `done` | `C`; job may have been booted out to release the lock | The candidate's locked commit wins if it got there first. The guard re-reads and loads `C`; otherwise it commits `restoring`. | `update_lock_sound`, `done_before_store_changes` |
| `restoring`, bootout through failed-package write | `C`, partial pair or `O`; backups retained | The re-run guard repeats bootout and hash-checked restoring copies. A repeated failed-package write is idempotent by request ID. | Guard interruption matrix, `plist_change_ordering`, `no_update_loop` |
| End state before bootstrap, cleanup or finalization marker | Matching `C` or `O` in the successful cases | The guard resumes finalization. It preserves a newer arm and considers it before going idle. A retry after a finalized failure starts fresh even with the same request ID. Later logins with neither unfinished work nor an arm leave the agent job alone. | Guard interruption matrix; B arms while A finishes; same-ID retry after rollback with guard restarted; idle login |
| Guard disabled after acknowledgement while a bad candidate is starting | Candidate can't serve; launchd cannot run the guard | R17 requires the owner to re-enable the guard or repair the install. | Unavailable-guard projection |
| Five restore failures | Pair on disk depends on the error | R17 allows repair by the owner. The guard attempts bootstrap and an eligible agent reports the failure. | Restore retry limit and failed-state serving |

The prior audit on macOS 26.7.3 (25G342) established that bootout leaves
an unloaded job absent (`launchctl print` exited 113), and bootstrapping a
failing candidate without a live recovery job ran the candidate three
times (exit 42 each time).

The earlier scratch handoff probe measured a kick taking 10.01 s inside
launchd's throttle window. Killing the installer after the durable
`activating` write left the unloaded agent absent until another kick
because the old preflight had already let the guard exit. Both labels
were removed. The armed handoff keeps the guard available across that
write; the 30 s acknowledgement bound allows for the measured throttle.

The scratch handoff probe recovered an unloaded agent after the installer
wrote `activating` and died before issuing another kick. The compiled
guard recovered after it was killed following agent bootout and after a
cold bootstrap with a failing candidate. `launchctl list` confirmed
cleanup. A kick to a running guard returned 0 and preserved its PID. A
kick inside the throttle returned 0 after about 10 seconds. Bootstrapping
a disabled unloaded job returned 5. Disabling an already loaded job
preserved its PID and its process still restarted after a signal.
`launchctl print` reported the loaded plist generation. The shell probe
could not observe macOS background-item notifications.

### 3.5 Mixed versions

| GPUI | Agent | Behaviour |
|---|---|---|
| Stage 8 | Stage 8, same build | Normal |
| Stage 8, newer build | Stage 8, older build | GPUI sends `RequestUpdate { when_idle }`. Views needing a newer capability show **Update agent** until done |
| Stage 8 | Before Stage 8 (no `content_v1`, `lifecycle_v1`, or `agent_update_v1`) | The installer finishes a staged transition when work is idle or the owner opts to restart. The waiting row offers **Copy install command** and **Copy command that ends open terminals**. Health takes one `Handshake` per connection and uses HTTP/2 socket closure when there is no Lifecycle service. **Start agent** works. Local content, artifacts, editor, image attach and terminal logs require the later capabilities |
| Before Stage 8 (rolled back) | Stage 8 | The old GPUI works: every Stage 8 change is additive, and it sends no `gitterm-stage8` header, so the legacy read shapes serve it. It brings back its own helpers (log server, temp pages, editor spawn) and its 5 s loop, which never downgrades the agent (`older_than`). Its bundle carries the old `install` and is outside the Stage 8 guard contract. Stage 4 and 6 floors still apply. Stage 9's guard and client floor close this window |
| Stage 8 Preview | No agent installed, or installed agent before Stage 8 | Preview spawns P1 and P2 from its own bundle through the named exception (§3.6) |
| Stage 8 Preview | Stage 8 agent installed but down | While the lifecycle panel is visible, Preview shows "Preview needs the GitTerm agent. Start it from GitTerm." with **Show agent log** (§3.6) |
| Stage 8 | Remote host before Stage 8 | Remote reads use the legacy `ReadFile`/`ListDir` shape (§2.2). Other Stage 8 actions do not apply to remote hosts |
| any | Agent refuses the client's floor | "This GitTerm is older than its agent. Update GitTerm." |

Install the slice 5B desktop only after both Macs' agents advertise
`content_v1`, `artifacts_v1` and `logs_v1` from the Part A deployment.
Ship the image uploader with an agent advertising `image_stream_v1` as
well. The compatibility outcomes above remain available during mixed
versions.

### 3.6 Preview, Safe Mode and custom roots

- **The spawns GPUI Preview makes at the Stage 7 batch pin.**
  - **P1, Claude Preview chat** (`S/chat/preview_agent.rs:133-175`):
    argv `["serve", "--preview-claude", <root>, <cwd>, <uid>]`. The child
    inherits the environment. stdin carries one JSON line of
    `PreviewTools` and stdout returns one endpoint line.
  - **P2, Preview task agent** (`S/task_host_preview.rs:27-60,112-139`,
    `BIN/main.rs:156-169`, `A/server/preview_tasks.rs:104-107`):
    argv `["serve", "--preview-tasks", <scratch>]`. It clears the
    environment, copies only `HOME`, `PATH`, `GITTERM_V6_CONFIG_DIR` and
    `GITTERM_V6_AGENT_CONFIG_DIR` when set, sets `TMPDIR=<scratch>` and
    runs with cwd `<scratch>`. The child binds ephemeral loopback and
    prints its address. The launcher rejects ports 8797–8799.
  Both entry points used `attach_binary` at the Stage 7 pin. The
  Stage 8 paths use the same argument vectors and the bundle binary.

- **Preview** gets its agents from the local agent (D11): a local-owner
  `PreviewAgent { root, package, kind }` stream (`preview_agent_v1`), where
  `kind` is `tasks` (P2) or `claude { cwd, uid, tools }` (P1). `package` is
  the Preview bundle GPUI runs from. The local agent runs **the Preview
  bundle's own agent binary**, never its own, because a Preview build is
  normally newer than the installed agent and must test its own agent
  code. Before starting it, the local agent verifies that binary with the
  package checks of §3.4 (signature, identifier, ownership and
  permissions). Any version is accepted, since Preview is a scratch root
  with no user store. It copies the binary into
  `<agent root>/preview/<sha256>/gitterm-v6-agent`, checks the copy's
  hash, and runs that copy with P1's or P2's argument vector, so the bundle
  cannot be changed between check and exec. The copy also passes
  `codesign --verify --strict`. Preview skips the update-only version
  comparison, live-store support check, and self-check against installed
  stores. The stream returns the endpoint and token path. Closing the
  stream or stopping the agent closes child stdin, reaps the child and
  kills its dedicated group. An admitted Preview launch counts as open
  work during startup and while the child is running. A when-idle update
  lists Preview agents as a blocker. Update now stops them.

  The shared agent storage check refuses equal, parent, child, case-aliased
  and symlinked paths against the running agent and desktop roots. The
  agent creates private scratch under the validated Preview root. It seeds
  P2 from the desktop task file when present. The newest three copies are
  retained. Inherited file leases protect the running copy and its scratch
  across supervisor restarts. Admission sweeps unleased `agent-scratch-*`
  directories in that Preview root. Scratch from a build that pinned only
  its copy is eligible once there are no pinned copies. Copy pruning also
  runs after the child exits. Preview serializes the copy directory’s file transactions on
  blocking workers. Package inspection, copy, hash and process creation
  also run on blocking workers.

  The helper environment is built from scratch. `HOME` is the scratch
  home, `TMPDIR` is the scratch directory, and both GitTerm config
  overrides are in scratch. For a Claude launch, the desktop's absolute
  `PATH` entries precede standard install and system directories. The
  helper resolves `claude` on that path and supplies it to the fenced
  Claude environment, including version-manager runtime binaries.
  `USER`, `LANG` and proxy variables are absent. `GITTERM_V6_PREVIEW_ACCOUNT_HOME` preserves the
  helper’s protected-root checks and Claude’s existing Keychains link.
  Claude gets its own fenced environment when the helper starts it. The
  agent writes the tools JSON through stdin and discards helper stderr.
  An unbundled development run has no package and gets no Preview agent.

- **Preview never touches the user's Live job.** It never calls the
  activation module (§3.3), never sends `RequestUpdate`, and offers no
  **Start agent**, **Update agent** or **Update now**. Its lifecycle panel
  is shown, which v6 hides, and holds the installed agent's read-only
  health connection only while the panel is visible. It reports the
  Preview agent's health and whether the installed agent is reachable. When the
  supervising agent restarts, the stream closes and Preview shows its
  child as stopped. Refocusing a Preview chat or opening Tasks starts
  another child on demand. When the installed
  agent is stopped, crash-looping, or refuses the token, the panel says
  "Preview needs the GitTerm agent. Start it from GitTerm." with **Show
  agent log** only. Preview does not spawn around it.
- **Compatibility spawn, until a Stage 8 agent is installed.** When the
  default root has no installation artifacts (launch plist, token, or
  installed binary), or its agent
  answers `Handshake` without `preview_agent_v1`, `S/chat/preview_agent.rs`
  spawns P1 and P2 itself (P1 and P2 launch sites above). Only those two argument vectors are
  allowed. They run only in Preview mode, only from
  `Contents/MacOS/gitterm-v6-agent` beside the running executable (the
  `~/.local/bin` fallback of `attach_binary`, `S/local_agent.rs:272-287`,
  is removed from this path), and the Preview panel says "Preview agent
  started by GitTerm Preview (this Mac has no up-to-date GitTerm agent)".
  P2 starts when Tasks is opened. Launch and quit leave the helper stopped.
  The app-run task agent keeps the existing app-side seed and scratch
  setup until Stage 9.
  This is an app-run path chosen by agent capability, not a fallback for a
  down agent: it does not run when the agent is installed but unreachable.
  It is the second, named spawn exception in the slice 6 guard, and it is
  deleted at the Stage 9 client floor, with the legacy content shapes
  (§2.2).
- **Safe Mode** shows the health panel and allows explicit **Start agent**,
  **Update now** and **Cancel**. The automatic update request is disabled
  (D12).
- **Custom roots and addresses** come from `GITTERM_V6_AGENT_CONFIG_DIR` and
  the agent's `config.json`, discovered as today (`S/local_agent.rs:166-208`).
  One `AgentHealth` per pinned endpoint and root.

## 4. R4: fan-out, idle cost and real size

Real size: 70 panes, about 40 workspaces, thousands of saved chats, about
900 tasks with thousands of delegation records (the Stage 5 rehearsal used a
23.7 MB task store with 824 tasks), and a 10,000-event chat.

### 4.1 Health

| | v6 today (G2–G4), every 5 s | Stage 8 |
|---|---|---|
| Client, connected and idle | 1 Tokio runtime built and dropped, 1 token stat, 1 TCP connect, `Handshake` (executor mutex plus a walk of every delegation), `ListClaudeChats` (all chats plus all closed UIDs), and 1 process spawn (`--version`): 12 spawns and 24 RPCs a minute | 0 timers, 0 repeat RPCs, 0 spawns |
| Agent, idle | Serves those 24 RPCs a minute | 0 work |
| On a real change | Seen up to 5 s late | One snapshot (under 1 KB) per subscriber, coalesced to at most 4 per second |
| Client, agent down | One probe every 5 s, with a runtime build | Backoff to one connect every 30 s; no runtime build, no spawn |

**Counters.** `chats_busy` and `chats_awaiting_input` change at the chat
state transitions the registry already makes. `workers`, `runs` and
`delegations_open` change at the executor's launch, exit and
delegation-status commits. `terminals` changes at agent PTY session spawn
and exit. Each is O(1) per transition. Update waits are bounded to an
in-flight receipt and run off the main and async executor threads.
They read one small receipt and perform no work proportional to the
number of panes or the length of a chat. An idle guard exits after
checking for unfinished work. A debug-build check
compares counters with a full enumeration after each transition in tests;
production never enumerates for health.

**Redraw.** A health event compares the built rows for each visible surface.
With Settings closed and the banner unchanged, Shell renders zero times.
With Settings open, identical text and actions notify nothing. A visible
change can re-enter Shell once through GPUI's ancestor invalidation, without
calling `prepare_render` or rendering the cached spine, session strip,
workspace bar, Work sidebar, or hidden panes. The visible pane and one
workspace panel may render once. A counter-only change in Settings arms a
single trailing one-second timer. State, text and action changes draw
immediately. Startup windows draw separately. The main-window banner
invalidates its own view only when its built row appears, disappears or
changes. Its position keeps the cached chrome in place.

### 4.2 Logs

| | v6 with **Mirror:on** | Stage 8 |
|---|---|---|
| Idle, nobody browsing | Every 15 s, export every main terminal in every workspace, hidden ones included: about 70 export jobs, up to the scrollback of each (around 1 MB at 10,000 lines), so up to roughly 70 MB of string copies per round | 0 work. The listener sits idle |
| One page request | Reads the last snapshot | Copies ≤ 2 MiB of retained output and replays it off the executor with the recorded viewport changes. The page is capped at 2 MiB |
| Index request | All snapshots | Session names only |

Mirroring raises the retained byte cap to 2 MiB for each qualifying session.
At 70 terminals that is 140 MiB of ring capacity while mirroring is on, plus a
bounded resize timeline per terminal. There is no retained log emulator per
session. A render holds at most 2 MiB of copied input and one temporary grid.
Two renders can run at once. Replay bounds pathological viewport dimensions
and grid size. With mirroring off, the 256 KiB detached tail and the existing
attached limit apply. The reattach replay and the 1 MiB live backpressure
limit are unchanged in either state. A settings change to off trims the
rings once. Per output chunk, extra work while mirroring is on is bounded by
the bytes appended and resize records evicted from the fixed-size timeline.

No file is written per terminal log event. The agent's two launchd logs
rotate on the hourly tick. Repeated identical agent diagnostic lines
collapse per 60 s.

### 4.3 Content, artifacts and maintenance

- Opening one file: one `ReadFile` stream, at most 1.5 MB
  (`MAX_INLINE_WEBVIEW_BYTES`) in 64 KB chunks, channel depth 4, so at most
  256 KB buffered. Rendering stays on a GPUI worker thread, as today
  (`S/content/window.rs:283-349`). Work is proportional to the file's size and
  never to the chat or store size.
- Listing: proportional to the entries of one directory. Files-tree
  expansion lists one directory per expand, as today.
- `CreateArtifact`: one write of the page; the sweep lists at most a few
  hundred entries.
- Turn snapshot maintenance: the same work as v6's sweep, but once per host
  instead of once per GPUI instance, and also with GPUI closed. The first
  sweep is one hour after startup. A saved chat can still be cleaned on close.
- Image preparation: one `sips` run per attached image, bounded to one
  concurrent preparation per agent and 30 seconds per process. Requests
  stream bounded chunks. The composer queues preparations in order.

### 4.4 Budget tests

- The unchanged 71-pane `idle_redraw_tests::big_workspace_attention_pulse_budget`
  (20 attention pulses, 2 base clock ticks, at most 22 raw spine renders in
  ten idle seconds).
- `health_event_renders_only_status_views`: at 70 panes and 40 workspaces,
  check 100 changes with Settings closed, 100 identical open rows,
  100 counter changes in one second, one visible state change, and a
  banner appearing once. Assert the Shell, prepare, cached chrome, sidebar
  and hidden-pane budgets above. Compare a full health frame, an attention
  pulse and a Shell-only frame with a 10,000-event visible chat in debug
  and release. In debug the health frame must be no slower than the pulse.
  In release, it may take up to 2% longer than the pulse median and must
  stay within 1 ms of the Shell-only frame. Three standalone release
  runs were 0.1% to 1.4% over the pulse median. The health frame draws
  when the agent's state changes.
- `idle_lifecycle_does_no_work`: ten connected idle minutes (simulated
  clock): zero repeat lifecycle RPCs after Watch connects, zero process
  spawns, and zero timers registered by lifecycle code.
- `idle_health_never_enumerates`: an agent with 5,000 closed chats and 3,000
  delegation records serves `Lifecycle.Watch` for ten idle minutes without
  enumerating Claude chats, closed chat UIDs or task activity
  (instrumented counters).
- `terminal_logs_idle_zero`: Mirror on, 70 sessions, no request for ten
  minutes: zero exports.
- The agent idle CPU budget from Stage 7, re-run with Stage 8 on.

## 5. Slices, in order

Every slice passes the root gate (`cargo fmt -- --check`, `cargo clippy -- -D
warnings`, `cargo clippy --features excalidraw -- -D warnings`, `cargo test`,
`cargo test --features excalidraw`) and the GPUI gate from ci.yml, with real
exit codes. Each test listed fails if its slice is reverted.

**0. Re-pin and measure (plan only).** §1.8 records the surviving code at
`56625bff`. §3.6 records both Preview command builders. The P1/P2 executable
and environment checks were by source inspection, without launching the
app or its agents.

**Scratch launchd measurement.** On macOS 26.7.3 (25G342), a unique
`org.example.gitterm-stage8-fixture.<uuid>` LaunchAgent ran a shell fixture
in a private `mktemp -d` root. It used `RunAtLoad`, `ThrottleInterval=2`
and `KeepAlive.SuccessfulExit=false`; the fixture exited 0 for the stop
case and 42 for the crash loop. The top-level fields of
`/bin/launchctl print "gui/$(id -u)/$label"` were:

| Case | `state` | `runs` | `last exit code` |
|---|---|---:|---|
| Running | `running` | 1 | `(never exited)` |
| Stopped, still loaded | `not running` | 1 | 0 |
| Crash-looping between launches | `spawn scheduled` | 4 | 42 |

All three prints exited 0. Nested endpoint states also say `active`;
the parser must use the top-level fields. The scratch job was booted out
and a final print confirmed absence. The crash fixture was sampled between
starts; a failed process's launch count alone is not a status.

**Awake time verified in source.** Rust 1.100.0
(`0ef1bc386059596dada8fb65b50425aab2ea637a`) delegates
[`Instant::now`](https://github.com/rust-lang/rust/blob/0ef1bc386059596dada8fb65b50425aab2ea637a/library/std/src/time.rs#L285-L287)
to the Unix implementation, whose
[Apple `CLOCK_ID`](https://github.com/rust-lang/rust/blob/0ef1bc386059596dada8fb65b50425aab2ea637a/library/std/src/sys/time/unix.rs#L54-L74)
is `CLOCK_UPTIME_RAW`. It advances only while the machine is awake.

**Owed to the gate operator.** Real Live version-child launches per minute,
`ListClaudeChats` response size, and time spent walking delegations on
Handshake. Use the authenticated read-only listener and the operator's
existing credentials. In a private shell, set `agent_addr` and
`agent_token` from the authorized connection, and `live_pid` from the
top-level `pid` of the read-only launchctl print. Keep the trace and
response data local:

```sh
live_service="gui/$(id -u)/com.cree8.gitterm.v6.agent"
/bin/launchctl print "$live_service"
sudo /usr/bin/fs_usage -w -f exec -t 60 > "$audit_dir/exec.txt"
rg 'gitterm-v6-agent' "$audit_dir/exec.txt"
grpcurl -plaintext -H "authorization: Bearer $agent_token" \
  -proto proto/gitterm/agent/v6/agent.proto -d '{}' "$agent_addr" \
  gitterm.agent.v6.GitTermAgent/ListClaudeChats > "$audit_dir/chats.json"
wc -c < "$audit_dir/chats.json"
jq '[(.chats // [] | length), (.closedSessionUids // [] | length)]' "$audit_dir/chats.json"
/usr/bin/sample "$live_pid" 60 1 -file "$audit_dir/agent-samples.txt"
rg 'task_activity|activity_count' "$audit_dir/agent-samples.txt"
```

Use the exec trace to count children of the GPUI PID over that minute.
The profile is a sample of time in the delegation walk, separate from
end-to-end RPC latency. If the installed binary has no usable symbols,
repeat with a symbolized scratch agent and representative data.

**Owed on a populated scratch agent.** Measure time to an authenticated
Handshake after an exit under KeepAlive and after `kickstart -k`. Only the
operator's newly bootstrapped job and isolated roots may be used, on
ephemeral ports outside 8797–8799. Set `scratch_service`, `scratch_pid`,
`scratch_addr` and `scratch_token` from that job and run from the checkout:

```sh
ready() {
  /bin/launchctl print "$scratch_service" |
    awk -v old="$scratch_pid" '$1 == "pid" && $3 != old {ready=1} END {exit !ready}' ||
    return 1
  grpcurl -plaintext -max-time 1 -H "authorization: Bearer $scratch_token" \
    -proto proto/gitterm/agent/v6/agent.proto \
    -d '{"clientName":"stage8-bench","protocolVersion":1}' "$scratch_addr" \
    gitterm.agent.v6.GitTermAgent/Handshake >/dev/null 2>&1
}
wait_ready() {
  for attempt in $(seq 1 300); do
    ready && return 0
    sleep 0.1
  done
  return 1
}
time (kill -TERM "$scratch_pid" && wait_ready)
scratch_pid=$(/bin/launchctl print "$scratch_service" | awk '$1 == "pid" {print $3; exit}')
time (/bin/launchctl kickstart -k "$scratch_service" && wait_ready)
```

Start the readiness wait only for the scratch supervisor, and use its new
bound address if it changes across starts. Until measured, 90 s remains
the provisional guard deadline. Slice 4 sets it to at least three times
the slower measured restart plus store-open time (§3.4).

**1. Health projection (agent, additive).** Counters, `Lifecycle.Watch`,
`lifecycle_v1`.
- `health_counters_match_enumeration`: a reproducible seed shuffles PTY
  sessions that fail to start, exit with an error, or are stopped. Compare
  counters with a full enumeration after each PTY transition and at
  scripted chat, worker, run, delegation and shutdown checkpoints.
- `health_streams_only_on_change`: no event without a transition; a burst of
  50 transitions yields at most one event per 250 ms.
- `idle_health_never_enumerates` (§4.4).
- `watch_projection_per_principal`: the §2.6 row.

**2. Content reads with grants (agent, additive).** `workspace_uid` shape on
`ListDir`/`ReadFile`, `signature`, `ListDocuments`, `content_v1`.
- `grant_set_reads`: workspace directory, repo, task checkout, document root,
  guidelines file and each listed provider config file succeed; an unlisted
  file beside a provider config file, `ListDir` on a file grant, an
  unrelated root, `..`, symlink escape, another workspace's checkout and
  another host's UID fail.
- `read_swap_race_refused`: a directory component, and separately the
  leaf, replaced by a symlink to an outside file between canonicalisation
  and open is refused (`O_NOFOLLOW_ANY`, `O_NOFOLLOW`), and no byte of the
  outside file is returned. A directory moved out of the root between the
  leaf open and the `..` walk is refused.
- `hard_link_inside_root_served`: a file inside a workspace root whose
  inode also has a name outside every root is served through the root
  path, by the new shape and by the legacy shape. A file whose only name
  is outside is refused. The implementation never calls `F_GETPATH` (a
  source check in the test module).
- `list_dir_from_descriptor`: a directory that is swapped for a symlink to
  an outside directory after it was opened still lists the opened
  directory's entries, and never the outside directory's.
- `root_case_and_tmp_aliases`: a workspace whose directory is recorded with
  different letter case (on a case-insensitive APFS volume), and one
  recorded as `/tmp/<x>` while canonical as `/private/tmp/<x>`, serve
  their files and listings. A `..` and a symlink escape from each are still
  refused. The same holds for the legacy shape, as an older remote Mac
  sends it.
- `special_files_refused_without_blocking`: a FIFO with no writer, a
  directory and `/dev/zero` reached through a grant are refused within
  100 ms.
- `legacy_read_refused_for_stage8_callers`: with `gitterm-stage8: v1`, the
  legacy `ReadFile` shape and legacy file listing are refused and the
  directory-only picker `ListDir` succeeds; without the header all three
  behave as v6.
- `reload_skips_unchanged`: a re-open with a matching `if_signature`
  returns `unchanged` and no bytes; after a same-length write with a new
  mtime, and after a length change with the mtime kept, it streams the new
  content. Slice 5 covers reopening the same file in a pop-out window
  and an inactive workspace without a `Repo` subscription.
- `read_stream_bounded_and_cancellable`: a 50 MB file stops at the cap with
  `truncated`; dropping the stream stops reads within one chunk.
- `legacy_shapes_unchanged`: the existing `list_dir_*` and `read_file_*`
  tests pass unmodified for callers without the header.
- The principal rows of §2.6.

**3. Artifacts, editor, images, logs and maintenance (agent, additive).**
`CreateArtifact`, `OpenInEditor`, `PrepareImage`, terminal-log listener and
`OpenTerminalLogs`, agent log rotation, hourly maintenance tick with turn
snapshots in the present desktop folder, `artifacts_v1`, `logs_v1`, and the README
log-server lines (§2.4).
- `artifact_written_by_agent_and_swept`: file mode 0600 in a 0700 directory,
  agent-chosen name, 25 h old artifacts removed on the next create, the
  201st oldest removed; a retry with the same `request_id` returns the same
  path and writes nothing.
- `editor_launch_from_settings`: a fixture editor script records its argv
  and environment; an outside-grant path is refused; a non-zero exit inside
  the window is reported.
- `prepare_image_matches_v6`: the fixtures compare byte-for-byte against
  the GPUI pipeline's TGA, `sips`, and base64 operations. GPUI's
  `prepare` is private to its attachment view in the separate GPUI Cargo
  workspace, so the agent test invokes those operations on the same pixels.
  Companion tests cover scratch cleanup on failure, cancellation, and timeout,
  plus a relayed response above 4 MiB and a request near the 30 MiB input limit.
- `terminal_logs_on_request`: pages only with the start's token, only from
  loopback, only while the setting is on; 2 MB cap; zero exports while idle;
  a restart issues a new token and the old URL gets `404`. Exercise explicit
  launch/attach placement, worker tabs, resize replay, truncated alternate
  screens, retained history, immediate trim on toggle-off, unchanged
  reattach/live limits and the bounded render queue.
- `terminal_logs_hardening`: a wrong, short or one-byte-off token and an
  unknown path all return the same empty `404`; a foreign `Host` header gets
  `404`; `POST` gets `405` and `OPTIONS` gets no CORS headers; every
  response carries `Referrer-Policy: no-referrer`, `Cache-Control:
  no-store` and the CSP; a session named `<script>` and output containing
  `</pre><script>` render as text; Copy, Search and Refresh still work
  under the CSP (page-test harness); the captured agent log contains no
  token.
- `agent_logs_rotate`: a 21 MB stderr log is rotated at start and on the
  tick; fd 2 writes land in the new file.
- `turn_snapshots_maintained_without_clients`: with no client connected,
  expired snapshots are removed after the tick and after a chat closes.

**4. Update, repair and rollback (agent and installer).** Receipt state
machine, package verification, drain, supervised activation and restore,
the update lock and executable identity, `apply-update`, `update` (with the
transition), `selfcheck`, `launchd-plist`, `update-guard`, `rollback`
and `rollback --before-done`, `--store-support`,
`package_path`, the failed-package record, the `install-gpui.sh` step and
`--rollback-agent`, and the release rule in `README.md` and the mini deploy
recipe (§3.1). Drain also waits for in-flight task publish, checkout
cleanup, worktree actions, recovery jobs, worker exits still awaiting a
commit, and delegation runs whose task panicked. The activity counters
do not cover these operations. Tests use a fake supervisor (the existing
`Launchctl` trait, `BIN/install.rs:14`) and package fixtures.
- `update_waits_for_idle`: `when_idle` with two workers stays pending and
  reports `blocked_by`; it proceeds when the counters reach zero.
- `idle_update_counts_terminals`: `when_idle` with no workers and one live
  PTY session stays pending with `terminals: 1` in `blocked_by`; `now`
  proceeds and marks the pane "agent restarted".
- `staged_copy_is_verified`: the checks run on `.next`, not the package
  (a fixture swaps the package binary after the copy; `.next` still
  verifies by its own hash); a package changed while pending restages under
  a new receipt; a changed `.next` fails.
- `selfcheck_refuses_bad_candidate`: candidates that exit before their main
  logic, hang, report the wrong version, or fail to open a store read-only
  each fail the update before `draining`, with no worker interrupted and
  the hash recorded as failed.
- `watchdog_restores_prev`: the supervised guard restores the old pair
  after a candidate passes its self-check but exits, hangs, or crash-loops
  in `starting`. The supervisor records bootout and bootstrap on restore.
  The guard runs independently of both the old and candidate processes.
- `transition_update_guarded`: the installer's `update` against a
  pre-Stage-8 fixture agent (no `lifecycle_v1`). A transition candidate
  that **exits before its main logic** is refused by the self-check: the
  fake supervisor records no `bootout`, the old agent keeps serving, the
  hash is recorded as failed, and the script exits non-zero after
  installing GPUI. A candidate that passes the self-check but never writes
  `done` is rolled back by the guard. The supervisor records `bootout`,
  `bootstrap`, then `bootout` and `bootstrap` again, and afterwards the
  executable is the old binary and the plist is byte-identical to the old
  one. A good candidate writes `done`, and the script prints
  `done <version>`.
- `transition_rollback_before_done`: `install-gpui.sh --rollback-agent`
  during a transition receipt in `activating` restores the old binary and
  the old plist and records the hash as failed. Once the receipt is `done`,
  it is refused with the reason.
- `update_lock_sound`: the lock file's inode is unchanged across receipt
  writes. Over 200 randomized races between candidate commit and the
  deadline, exactly one of `done` or `rolled_back` wins. A candidate
  holding the lock past the deadline is booted out, and the guard
  re-reads the receipt under the freed lock.
- `only_candidate_writes_done`: only the verified running image in
  `starting` writes `done`. Both images wait without serving in
  `activating` or `restoring`. The test replaces the path after exec
  and checks that image identification refuses it. The mapped file
  identity agrees with `fstat(current_exe())` for an unchanged binary.
- `watchdog_deadline_is_awake_time`: with the guard clock injected, a
  simulated ten-minute sleep in `starting` pauses uptime and cannot
  cause rollback. The candidate then writes `done`.
- `never_ran_is_not_failed`: activation that fails before moving to
  `starting` restores the old pair and reports `candidate_never_ran`
  without suppressing the next attempt.
- `plist_change_ordering`: activation and restore both record bootout
  and absence, binary replacement, plist replacement, a final
  absence check and bootstrap. The inputs remain available to repeat
  either replacement. The restored plist is byte-identical.
- Guard interruption matrix and scratch launchd run as described in
  the §3.4 audit. Test each interruption from arm write through first
  guard action, including installer death with the job loaded and
  unloaded, both rollback entry points, activator PID reuse, guard
  death while armed, cancellation, another activator arming during
  finalization and retrying a rolled-back request ID after guard restart.
  Also test that an unavailable guard prevents drain,
  a damaged backup is rejected, and no unfinished receipt means no
  work at login. The guard's own executable is not a restore source.
- `no_update_loop`: after a failure, the derived automatic `request_id`
  from a reconnecting GPUI and a re-run installer returns the failed
  receipt with `package_failed_before` and runs nothing; an explicit retry
  runs again. **Rollback then auto-update:** after a `done` update, an
  explicit `.prev rollback` records the rolled-back package as failed.
  GPUI, newer than the restored agent, reconnects and sends its automatic
  `RequestUpdate`, which returns `package_failed_before` and runs nothing.
  **Retry update** runs it.
- `repair_keeps_good_prev`: an equal-version repair with the same binary
  leaves `.prev` byte-identical.
- `update_now_interrupts_once`: live workers become Interrupted once
  (Stage 5 path); terminal panes are marked "agent restarted".
- `package_trust`: wrong path, wrong identifier, broken signature,
  group-writable bundle, older version and missing store support are each
  refused with their own error.
- `update_receipt_resumes`: a crash at each state resumes the same receipt;
  an installer retry with the same `request_id` resumes; two clients
  requesting together get one receipt.
- `done_before_store_changes`: the new binary writes `done` before it
  admits a request or runs a one-way activation (instrumented order).
- `rollback_requires_store_support`: refused for a `.prev` without the flag;
  `.prev rollback` and `install-gpui.sh --rollback-agent` both work while
  the current executable is a binary that exits at once.
- `install_script_updates_agent` (`tests/gpui-bundle-scripts.sh`): no agent
  → `install`; busy old agent without `--restart-agent` → GPUI installed,
  agent untouched, message printed; `agent_update_v1` agent → `RequestUpdate`
  with the derived ID, then the final receipt state printed; a failed
  package hash is refused without `--retry-failed-package`. The script
  exits non-zero for `failed`, `rolled_back` and a refused package, with
  the GPUI bundle installed in each case.
- Restart with live attempts: the Stage 5 restart fixture runs through an
  update and every attempt ends Interrupted with its checkout released on
  proof.

**5. GPUI cutover.** Viewer, Files tree, plans viewer and folder picker read
through §2.2. **Open in browser** uses `CreateArtifact`; **Open in editor**
uses `OpenInEditor`. Additive `PrepareImageStream` serves attachments
with in-process thumbnails. Mirror toggles the `HostSettings` field and **Open terminal
logs** opens the URL; `AgentHealth` and §3.2's states replace the loop;
`S/os_activation.rs` holds G6 within the §3.3 bounds; `G/macos.rs` uses
`cx.open_url`; Preview uses `PreviewAgent` (agent side in this slice:
`preview_agent_v1`, binary verification and the copy) and keeps the named
compatibility spawn (§3.6). Delete L1–L4, W1–W3, E1, E4, G2–G5 and the GPUI side of
E5. The owning agent recreates the recorded directory on the explicit
**Recreate directory & resume** action (W10).
- Task checkout admission currently matches the task's saved workspace
  name and repository directory (`A/task_host.rs`, `content_task_checkout`).
  Renaming the workspace breaks that match. Resolve task ownership by
  stable workspace identity in slice 5, preserving admission for existing
  task records.
- Remove the GPUI startup and hourly snapshot sweep requests (M1). Snapshot
  maintenance and log rotation follow §2.4.
- `viewer_reads_through_agent`: an isolated GPUI with a fixture agent opens a
  file, a plan and a folder; the agent records each request; the GPUI
  process opens no file under the fixture workspace (file-access probe).
- `open_in_browser_writes_nothing_locally`: the opened URL is under the
  fixture agent root's `artifacts/`; `$TMPDIR` gains no `gitterm-gpui-*`.
- `lifecycle_states`: fake transports for each §3.2 row show the right text
  and action; **Start agent** calls the activation module once for two quick
  clicks; isolated roots and Preview never call it.
- `gpui_requests_update_when_newer`: a newer GPUI build against an older
  `agent_update_v1` fixture sends one `RequestUpdate { when_idle }` per
  connection, with the same derived `request_id` across reconnects and GPUI
  restarts, never re-sends after `package_failed_before`, and never runs a
  binary.
- `os_activation_bounds`: the built argument vectors equal the three
  allowed ones; the child sees an empty environment (fixture launchctl
  records it); a fixture launchctl that sleeps is killed at 5 s with the
  UI thread never blocked; with `$HOME` pointed elsewhere the plist path
  still comes from the account; a symlinked plist, a plist with another
  `Label` and one with other `ProgramArguments` are each refused without
  `bootstrap`; `print` output for a crash-looping job shows the
  update-failed state and no **Start agent**.
- `preview_runs_bundle_agent`: `PreviewAgent` runs the verified copy of the
  Preview bundle's binary (fixture binaries report their path), refuses a
  group-writable or wrongly signed bundle, and kills the child when the
  stream ends. P1 and P2 each reach the child with exactly their §3.6
  argument vector (the fixture binary records argv and environment).
  Against a fixture agent without `preview_agent_v1`, and with no agent
  installed, Preview spawns P1 and P2 from its own bundle through the
  compatibility spawn and says so. With a Stage 8 fixture agent installed
  but stopped, Preview spawns nothing.
- `preview_never_touches_live_job`: in Preview, every §3.2 state of the
  installed agent shows no **Start agent**, **Update agent** or **Update
  now**. The activation module and `RequestUpdate` are never called
  (counters), and the panel is visible.
- The §4.4 budget tests.

**6. Guard.** Extend `scripts/check-agent-only-host-apis.sh` and add a GPUI
source and dependency test:
- Gate behind core's `agent-host` feature, and add compile probes for:
  the removed `log_server` module, `editor::launch_command` and
  `launch_quiet_command`, and the three public `turn_snapshots` maintenance
  entry points. The host-feature control compiles the retained functions.
  `file_page` renders to a string. The source check guards the renderer
  against file writes and checks that `write_artifact` stays private to the
  agent's artifact service.
- `gpui_spawns_only_os_activation`: outside `cfg(test)`, no resolved
  `process::Command` (including smol and async-process), `posix_spawn`,
  `libc::system` or `libc::fork`
  in any GPUI crate except `S/os_activation.rs`, whose only program literal
  is `/bin/launchctl` and whose argument literals are within the §3.3 set
  (a planted `"bootout"` or `"-k"` fails), and the Preview compatibility
  spawn in `S/chat/preview_agent.rs`. Its program comes from
  `current_exe`'s `Contents/MacOS/gitterm-v6-agent`, never `home_dir` or
  `~/.local/bin`. Its argument vectors are exactly P1
  `["serve", "--preview-claude", <root>, <cwd>, <uid>]` and P2
  `["serve", "--preview-tasks", <scratch>]`. P1 inherits the environment.
  For P2 the guard checks the closed set of four inherited variables and
  `TMPDIR=<scratch>` from §3.6. Planted `"--token"`, `"install"`
  or `".local/bin"` literals, or a third vector, each fail it.
- `gpui_binds_nothing` covers socket bind and listen methods and the
  `serve`, `serve_with_shutdown` and `serve_with_incoming` methods.
  It also checks `TcpSocket` and `UnixDatagram`.
- `gpui_writes_no_artifacts`: no `std::fs::write`, `File::create`,
  `OpenOptions::…write/create/append`, `tempfile::`, `create_dir_all`,
  `rename` or `remove_*` outside `cfg(test)` except `G/stderr_log.rs` (D9),
  the Safe Mode launch marker in `S/safe_mode.rs` (W7), the empty startup
  restart marker in `S/startup_retry.rs` (W11). The scan also checks
  directory-builder creation and the Unix and libc write forms. The
  compatibility exceptions are the empty cutover and writer lease files
  (`.stage4-n-client.lock`, `.stage4-v-client.lock`, `.task-host.lock`,
  `.writer`) and their client root, the first Live selection
  `live-source.json` before the desktop floor activates, the atomic quit
  publication and post-replay removal of `presentation-outbox.json`, and
  the P2 scratch folder and task seed on the bundle compatibility path.
  An unreadable presentation outbox is reported and retained in place.
- `legacy_handlers_listed`: the agent's legacy `ReadFile`/`ListDir`
  handlers and the Preview compatibility spawn carry a `STAGE9-FLOOR`
  marker the guard counts, so Stage 9 can delete them.
- The repository, mirror and Stage 8 guards follow the shipped macOS
  module graph from each GPUI crate, including inline modules and
  `#[path]` declarations. They omit test-only code using configuration
  attributes. Stage 8 checks qualified paths, imports, aliases and
  re-exports. Planted source edits exercise each Stage 8 rule. An unused
  operation allowance fails the guard.
- The folder guard covers existence, directory, file and symlink probes,
  canonicalization, link reads and libc `stat`, `lstat`, `access` and
  `pathconf`. Allowed reads are identified by operand and purpose.
  The source scan covers `gpui/`. Effects through core, terminal or
  browser helpers are caught when the scan names the helper or a compile
  probe proves the helper is unavailable. Other indirect effects are
  observable on the path exercised by the process audit.
- `client_process_and_file_audit`: an isolated GPUI launch with a fixture
  agent runs launch, Start (fake activation), content open, Open in browser,
  Open in editor, image attach, Mirror on and Open terminal logs, an update
  request, and quit. The headless GPUI test platform handles the OS-open
  boundary. The fixture passes the decoded first image frame through the
  production upload path. The audit interposes process, socket and file
  syscalls during the client phases. It requires one successful fake
  activation, observes the Safe Mode marker, and rejects additional
  spawns, binds, listens and unlisted file effects. The stderr redirect has
  its own subprocess test because the audit uses stderr for its trace.
**7. Agent-down behaviour and release proof.**
- The isolated Preview launch and quit audit observes the Safe Mode marker's
  creation and removal plus the guarded client leases. The stderr redirect
  has its own subprocess test. The startup path starts no listener or child.
- With the agent stopped, booted out, crash-looping, with a bad token and
  with an old fixture binary: each §3.2 state appears, stale views stay
  readable, and every disabled action names its reason.
- **Update rehearsal on a scratch launchd label** (the Stage 7 bench-agent
  pattern, never the user's job): a real candidate binary that exits before
  its main logic is refused by the self-check; one built to exit under
  `starting` is rolled back by the guard within the deadline, the old
  binary serves again, and a second automatic request for that hash does
  nothing. A **transition** rehearsal on the same scratch label, from a
  pre-Stage-8 binary, is rolled back with its old plist when the candidate
  never writes `done`, and an explicit `--rollback-agent` then marks the
  package failed.
- Closed-desktop: with no client, terminal logs serve, turn snapshots are
  maintained, artifacts are swept, and a pending `when_idle` update applies
  when work ends.
- Mixed versions (§3.5), including an old remote Mac reading through the
  legacy shapes.
- The §4.4 budgets and build, test, lint and format with real exit codes.

The scratch launchd health check exercises the stopped, unloaded and
crash-looping jobs, a bad credential and a real pre-Stage-8 agent. Its
observer reconnects after each replacement. The retained Viewer check
requires browser dispatch to wait during the outage and the visible file
to reload when the owner returns.

The update checks verify signing-requirement refusal, self-check refusal,
startup rollback and restoration of an older binary with its original plist. They check for
unwanted retries after launchd's throttle interval. A separate transition
runs the real Stage 8 agent to a finalized `done` and verifies the
handshake and new plist. It confirms that guarded rollback refuses the
pre-Stage-8 binary without `--store-support`. The transition starts
with no guard plist and starts the guard image the update installs.
After `done`, the Stage 8 agent renames a workspace, archives a task, and
saves the chat tab's session reference. The README's offline restore
commands put back the retained pre-transition executable and plist and
start the old agent. The old agent reads the renamed workspace, archived
task, and saved chat.
The closed-desktop rehearsal starts with that transition, requests a
second update on the real running agent while a terminal is live, and
watches the update finish when the terminal closes. Run the full release
gate before installing on either Mac.

## 6. Behaviour changes versus v6

1. **GPUI no longer installs or updates the agent.** First install and the
   Stage 8 transition run from `install-gpui.sh`; later updates are done by
   the agent itself on GPUI's or the installer's request. Automatic update
   when idle is kept, now judged by the agent's own counters. On a fresh
   Mac, **Copy install command** means pasting the command into Terminal.
   After the first transition, a waiting update applies automatically when
   work ends. For the first transition, call the installed bundle's agent
   with `update --package <bundle>` once work is idle. Add
   `--restart-agent` to force it and end all work listed in §3.4.
   *Tell the owner.*
2. **`install-gpui.sh` also updates the agent.** It no longer leaves the
   agent for GPUI's next launch. When work is busy or a terminal is live it
   needs `--restart-agent`, or the update waits. It prints the update's
   final state, refuses a package that already failed unless told to retry,
   and the second Mac installs a release only after the first reports
   `done`. *Tell the owner.*
   If a package was explicitly retried and staged while work was busy,
   a plain repeat applies that same receipt once work is idle.
3. **An update still restarts the agent**, as in v6: workers end Interrupted
   and can be resumed, terminals restart, chats reattach. A `when_idle`
   update now waits for the agent's real activity, **live terminals
   included**, instead of two 5 s probes. With terminals open, the
   automatic update waits until the user presses **Update now**.
4. **Agent rollback** exists as `gitterm-v6-agent.prev rollback` and
   `install-gpui.sh --rollback-agent`, limited to a `.prev` that supports
   every active store receipt, and across the Stage 8 transition until the
   new agent reports `done`. A candidate that fails its self-check is never
   activated, the transition included; one that does not report `done`
   within the deadline (in awake time) is replaced by `.prev`, and the old
   launchd plist, by the guard. A failed package is not retried
   automatically, and an explicit rollback marks the package failed, so
   GPUI does not re-request it.
5. **Terminal logs** are served by the agent on an OS-assigned port behind a
   per-start capability URL. **Mirror** saves the host setting and enables
   **Open terminal logs** beside it. GitTerm passes the URL directly to the
   platform opener. The fixed, unauthenticated 33030–34029 port band ends
   and the URL changes on every restart, including updates. Pages render
   on request and work with GPUI closed. The 15 s desktop export loop and
   the desktop plans/docs feed are removed. Copy, Search and Refresh stay.
   Each Mac lists its own main terminals. The local owner supplies tab
   placement and titles at launch and attach. Attachments from other
   principals ignore placement. When Mirror is off, **Open terminal logs**
   is dimmed and its tooltip says “Turn on Mirror to open terminal logs.”
   The owning agent selects the recorded working directory or its
   recorded repository fallback. It prepares the same terminal shell
   recipe with the app's shell and locale, writes its zsh integration and
   any harness instructions under the agent root, and returns the folder
   and git root used. The agent removes the instruction files at exit.
   GitTerm uses the launch's git root for bottom-terminal labels.
   An earlier agent opens plain shells, with one retry at the recorded
   repo after a folder refusal. A start command that needs the shell setup
   reports “Update the agent to use this.” A running terminal still
   reattaches. Title-derived folders are resolved off the owning agent's
   PTY path and published when they change and on attach. A remote
   terminal follows its own host's paths. With an earlier agent the folder
   stays at its launch value. The phone does not request folder events.
6. **Open in browser** writes rendered local and remote pages to the local
   agent's artifact root, where they are swept after 24 h. A local file
   without a rendered page opens from its original location after agent
   admission. Remote content still requires a loaded preview. GitTerm
   invokes the platform URL opener.
7. **Open in editor runs the editor as the agent's child**, passing the
   requested line and using the launchd environment (PATH from the plist).
   An editor that needs a login shell's environment can behave differently.
   The existing nonzero-exit message and editor-in-terminal mode stay.
8. **File viewing, pop-outs, Files, Plans and Docs, provider previews and
   the folder picker use agent reads.** Live and Safe Mode reuse the
   existing local-owner connection. Preview opens a single local-owner
   connection on first use. If it cannot connect, it shows “Preview needs
   the GitTerm agent. Start it from GitTerm.” An older local agent shows
   “Update the agent to use this.” The shown document or listing stays
   visible when the connection closes. The Viewer shows “Showing the last
   loaded version.” followed by the reason. For a remote file the reason is
   “Can’t reach the Mac this file is on.” The connected remote editor
   tooltip says “Open this file in an editor on its own Mac.” A failed
   reopen retains the document and surfaces the failure. On same-file
   reopen, the document stays visible while the signature is checked. Older
   remote Macs use the legacy shape, omit the Stage 8 header, and always
   reload.
   Files pages its retained listing. Symlinked folders are shown and
   traversing them checks containment. The folder picker keeps the
   absolute-root, directories-only listing. File reads use granted roots
   and relative paths, with the provider path as part of the provider
   selector. Provider inventory comes from this Mac’s agent and is
   available only to its local owner. The previous sidebar read this Mac’s
   provider configuration, including when a remote workspace was selected.
   On a capable remote host, opening a file in the active task checkout
   uses the task’s grant. An older task record without a workspace UID
   still loses checkout access after a workspace rename.
   The Plans Viewer reads the complete Markdown document, including files
   above the ordinary viewer’s 1.5 MB inline limit. An outage leaves its
   read running. The connection notice clears when the agent returns.
   Large local plain text
   retains its lossy preview of the first 2,000 lines within 256 KiB and
   the existing large-file notice.
   Guidelines creation uses a fixed kind and writes the default text
   only if missing, with the existing permissions set by the agent’s
   umask. Preview checks guidelines through the agent. An absent file
   leaves the settings sheet open with its existing unavailable note.
   The agent creates the workspace docs directory when the local owner
   requests it on a catalog workspace’s harness launch. A directory
   creation error is logged and the launch proceeds. The Stage 7
   owning-agent directory recreation remains in place (W10).
   Task checkout controls use the existing presence feed and the agent
   admits launches. Files lists the workspace's docs grant before showing
   its section. Saved-chat recovery, fallback history rows, legacy
   remote-view restore and New Work recents use the local-owner
   `folder_facts_v1` RPC. It returns per-path facts for up to 256 paths
   and can list the names in one parent directory. An unknown folder or
   an unreachable agent gives no evidence of a missing checkout. The
   restore waits for one batch before opening the local terminal rows in
   saved order. A workspace with 70 panes makes at most one folder-facts
   batch for that restore. Shell launches and reattachments already have
   their own RPCs. Opening the Work view may make one additional history
   query when the index has no evidence that the folder exists. Chat-index
   updates reuse the open view's result. Files can open the docs grant separately.
   New Workspace waits for the parent's names and case behavior before
   enabling Create. Files count as occupied and a missing parent is empty.
   A failed catalog creation is rolled back at the agent when its own
   folder is still empty and unused. For a legacy document save, the app
   reports the result using an agent-issued creation ID. An older agent
   cannot roll back the folder. The catalog validates picked folders as
   part of their save.
   A test built the agent from the
   checkout, admitted the same workspace UID that Preview showed from a
   temporary catalog, and exercised ReadFile, ListDir and ListDocuments
   with direct GPUI workspace reads denied. *Tell the owner.*
9. **Attaching an image needs a ready agent.** The app reads the selected
   file, rasterizes the first frame and decodes thumbnails in process off
   the main thread. Each composer queues its attachments and the desktop
   admits one raster upload at a time across its chats. It streams the
   raster through `PrepareImageStream` and waits for preparation before
   sending, as in v6. The receiver checks the
   declared 256 MiB limit before buffering raster chunks. Only one image
   is prepared at a time across the agent. Encoder settings, output
   bytes, attachment limits and pre-send validation stay. Removing the
   pending image or closing the chat cancels its preparation. Before 5B,
   the composer showed only the completed thumbnail’s remove control.
   While preparing a single image, the composer now shows one remove
   control on the pending row. The completed thumbnail then has its own
   remove control. An agent that advertises artifacts but lacks streaming
   receives the legacy unary RPC for raster inputs up to 30 MiB. Larger
   inputs show “Update the agent to use this.” Other RPC limits stay in place.
10. **Agent logs rotate** at 20 MB and repeated lines collapse; v6 lets
    them grow.
11. **Turn snapshot cleanup runs once per host in the agent**, also with
    GPUI closed. Stage 8 keeps the existing desktop snapshot folder (D10).
12. **Distinct down states**: not installed, stopped, update failed
    (crash-looping), authentication failure, agent too old, app too old and
    update pending each have their own text and action. **Repair** is no
    longer a GPUI reinstall. "Not installed" offers **Copy install
    command**, which on a fresh Mac needs Terminal. *Tell the owner.*
13. **Preview's agents are started by the local agent**, which runs the
    Preview bundle's own verified agent binary. The local agent owns the
    new task scratch directory and seed. A running or starting Preview
    child blocks a when-idle update and appears in its waiting reason.
    Update now ends the child. The local agent starts the Preview task
    helper at launch. Only the compatibility task child waits for Tasks
    to open. Compatibility keeps the app-side seed and the two fixed
    argument vectors. Preview never starts or
    updates the user's installed agent.
    *Tell the owner (with D11).*
14. **Safe Mode shows the agent status** and allows **Start agent**,
    **Update now** and **Cancel**. The automatic request stays disabled.
15. **Preview needs the installed agent**, except on the compatibility path
    (no agent installed, or one that predates `PreviewAgent`). With a
    Stage 8 agent installed but stopped, Preview's chats and tasks do not
    start until the agent is started from GitTerm. A closed supervision
    stream shows the Preview child as stopped. Refocusing a chat or opening
    Tasks starts a new child on demand.
16. **Preview shows the lifecycle panel**, which v6 hides in Preview. It is
    read-only there and stays connected only while the panel is visible.
17. **Unbundled dev runs lose Preview's agent.** The `~/.local/bin`
    fallback of `attach_binary` for a `cargo run` Preview is gone.
    `PreviewAgent` verifies the signed bundle built by
    `scripts/bundle-gpui.sh`. The compatibility spawn requires the regular
    bundle binary in `Contents/MacOS` beside the running executable.
18. **Terminal log pages replay up to 2 MiB of raw PTY output.** v6
    exported the desktop's configured scrollback grid. The agent uses
    10,000 lines when the host has no saved scrollback setting. Right
    after mirroring is enabled, there is at most 256 KiB of earlier
    output. Normal-screen text from before a full-screen program is lost
    once that program has written more than 2 MiB. Older output lost to the
    ring, history limit or page cap is marked on the page. The listener
    only generates pages when requested. Main placement is supplied by
    the local owner, and task logs retain the task checkout folder name
    when one is available.
19. **`install-gpui.sh` exits non-zero when the agent update fails**
    (failed, rolled back or refused package), even though the GPUI install
    succeeded. Its last line says which part failed.
20. **The desktop shutdown barrier is in memory.** Quit still prepares the
    entities and waits for the named drains before releasing the lifetime
    lock. The agent still checks for an unresolved legacy marker before
    the initial task import.
21. **A missing network address no longer blocks local startup.** The agent
    serves this Mac while it waits to bind the configured remote address.
    The app's startup windows retry when the agent is unavailable.
22. **An imported tab can fall back to the first tab.** This can happen when
    there is no saved active index and the folder is spelled only through
    a link the catalog does not list.
    Opening a registered local worktree asks this Mac's agent for folder
    identities to find an existing tab with a different spelling. If the
    request fails or the agent is older, GitTerm uses published repo keys
    and literal paths.
23. **Repo settings use the owning agent's published folder identities.**
    The saved row and settings stay visible while the app waits for a local
    repo's key. Repo setting edits are refused until the key arrives.
    An older agent may ignore the open-folder claim. Repo setting edits on
    that agent show “Repo settings need an updated agent”.
24. **The per-repo guidelines switch waits for folder facts.** The agent
    resolves the main checkout for a linked worktree and reports whether
    that checkout is excluded. A missing folder uses the path as saved.
    The sheet asks when opened, after a save, and when the agent returns.
    An older agent shows “Update the agent to use this.” in place of the
    switch. A stopped agent or a failed request shows the reason there.

## 7. Decisions

Three kinds, as the review settled them:

- **Owner's call:** D9.
- **Coordinator calls to tell the owner:** D3, D5, D6, D11 with behaviour
  change 13, behaviour changes 1 and 12 (a fresh Mac needs Terminal for
  **Copy install command**), behaviour change 2, behaviour change 8, and
  the **W7 Safe Mode launch marker**: a second client file kept outside
  D9 (`<root>/startup-launch`, 36 bytes, written only by
  `S/safe_mode.rs`), because GPUI uses it to detect its own crash loop
  while the agent may be down.
- **Technical, as recommended:** D1, D2, D4, D7, D8, D10 and D12.
- **Decided by the coordinator:** D13.

1. **D1 · OS activation from GPUI.** Keep one module that runs
   `/bin/launchctl print|bootstrap|kickstart` with literal arguments for the
   default root, allowlisted by the guard, within the §3.3 bounds: no
   `bootout` and no `kickstart -k` (the guard checks the argument set), a
   cleared environment, a 5 s timeout off the UI thread, the home folder
   from the account rather than `$HOME`, refusal of a symlinked or
   mismatched plist, and a crash-looping job shown as update failed with
   the log. Alternatives: move to `SMAppService` (changes the install
   layout and needs a real signing identity), or launchd socket activation
   (does not cover a booted-out job). *Technical.*
2. **D2 · Who installs and updates.** The installer script for first install
   and the transition; the agent's own `RequestUpdate` afterwards; GPUI only
   requests. *Technical.*
3. **D3 · Package trust.** Ad-hoc signature integrity, the recorded
   installation path, the bundle identifier, owner-only permissions,
   monotonic version and store-receipt support, checked on the staged
   `.next` copy, plus a self-check of `.next` before any drain. There is no
   Developer ID, so the signature proves integrity, not origin.
   *Coordinator; tell the owner* that a Developer ID would be needed for
   origin checks.
4. **D4 · No Stage 8 client floor.** GPUI rollback to a Stage 7 build keeps
   working; its helpers return while it runs. Its bundle carries the
   old `install`, outside the supervised update contract. Stage 9's guard
   and client floor close that rolled-back-GPUI helper window, together with the
   legacy read shapes and the Preview compatibility spawn. *Technical.*
5. **D5 · Agent rollback** only to a `.prev` that reports support for every
   active receipt, run from `.prev` or the installer, never from the failed
   binary. Automatic restore by the guard only before the new binary
   writes `done`, which it writes before any store change; across the
   Stage 8 transition, explicit rollback is allowed until `done`. An
   explicit rollback marks the package failed. *Coordinator;
   tell the owner.*
6. **D6 · Terminal log server.** Keep it, in the agent, behind a hardened
   capability URL on an OS-assigned port (§2.4) that changes on every agent
   restart; drop the unused plans/docs and `/file` routes. Alternative:
   retire it, since GPUI never showed its URL. *Coordinator; tell the
   owner* (README lines 41 and 145 change, and bookmarks break).
7. **D7 · Save-dialog grant not built.** No GPUI save or export dialog
   exists; the guard keeps any future one agent-side, and that feature
   brings the master plan's per-gesture grant with it. *Technical.*
8. **D8 · Image attachments.** Agent `PrepareImage` keeping `sips`
   (byte-identical output). Alternative: in-process resize with the `image`
   crate in GPUI (no agent dependency, but different encoder output and
   EXIF/ICC handling). *Technical.*
9. **D9 · GPUI's own stderr log. Owner's call.** It is GPUI's diagnostic
   output, not application state, and it matters most when the agent is
   down. Recommended: keep `gpui.stderr.log` as the one client diagnostic
   file (20 MB, one rotation). Alternative: send client diagnostics to the
   agent, which loses them exactly when the agent is unavailable. (The Safe
   Mode launch marker, W7, is a separate exception and not part of this
   call: it is how GPUI detects its own crash loop.)
10. **D10 · Turn snapshot location.** Turn snapshots stay in the desktop
    folder through Stage 8. The agent is their only reader and writer (the
    five sites in §2.4). The agent root already holds a second store for
    history-only ACP chats, so a move would be a merge. If Stage 9 retires
    the desktop folder, the move happens at that floor as one rename, with
    no link and no rollback rule, after deciding how the two stores combine.
11. **D11 · Preview children are supervised by the local agent**, which
    runs the Preview bundle's own agent binary after verifying it. The
    child lives with the owner stream and counts as open work for updates.
    Preview never touches the user's Live job: no **Start agent**,
    no update request. This amends Stage 6 slice 4, which had GPUI spawn
    them. *Coordinator; tell the owner, with behaviour change 13,* in
    these words: GitTerm Preview keeps one app-run spawn path. It is
    chosen by the installed agent's capability (`preview_agent_v1`
    absent, or no agent installed), not by whether the agent is up. Every
    Preview run uses it until a Stage 8 agent is installed. It runs only
    the two fixed argument vectors of §3.6 from the Preview bundle, and it
    is deleted at the Stage 9 client floor.
12. **D12 · Safe Mode** shows status and allows the explicit Start, never
    the automatic update request. *Technical.*
13. **D13 · No special terminal-directory root; v6 behaviour.** v6's
    `terminal_cwd` fallback is the workspace's start folder
    (`S/data.rs:322,424-432`, used at `S/content/session.rs:764`), which
    is already in the grant set. Stage 8 adds no root for it and gives
    every principal the same grant set (§2.2). *Decided by the
    coordinator.*

Skipped, named once: recording retention (v6 has none), a remote update
action for the mini (its own supervisor; the release rule orders the two
Macs instead), an agent log viewer inside GPUI (the platform opener shows
the file), and a file watcher or feed-driven reload for the viewer (v6
reloads on re-open, §2.2).
