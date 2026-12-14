# TRU-150 · Stage 4 implementation: settings, session inventory, connections and Work

The source of record is Stage 4 of the agent-only master plan
(`AGENT-ONLY-master-plan.md` at `dcf7b315`), including its Principal model,
Store handoff and Done checklist. This plan also builds on:

- the device identity design (`AGENT-ONLY-device-identity.md`, final `3e4cee7e`);
- the Stage 3 plan in this tree (`.plans/AGENT-ONLY-stage-3-implementation.md`);
- the owner decisions HOST-OWNS-WORKSPACES, DEVICE-IDENTITY, AGENT-ONLY,
  IPHONE-DICTATION, PHONE-DEFAULTS-HOST, CATALOG-PRINCIPALS and
  MACS-EDIT-EACH-OTHER.

This plan does not restate those documents.

Line references are pinned to `b5564416`, the Stage 3 branch. Implementation
starts only after these are on `v6`:

- Stage 3;
- 1(b), 1(c) and 1(d) (1(b) and 1(d) are not ancestors of `b5564416`);
- device identity part 1 (verified admission, local-owner TLS proof,
  installation ID and the activation fence).

Re-verify the line references after that rebase.

**Precondition check, slice 0.** Rebase onto `v6`. Confirm the 1(b) agent owns
tasks and that 1(d) terminals are agent PTYs. Confirm `Handshake` carries
`installation_id`, and that the local-owner path is the mutual-proof TLS
listener. Record any changed rows of the inventory below in the PR.

## 1. Inventory (done is measured against this list)

`S/` is `gpui/crates/shell/src/` and `C/` is `crates/gitterm-core/src/`. "Desktop
root" is the Stage 3 `activation.source`, normally `~/.config/gitterm-v6`.
"GPUI root" is `~/.config/gitterm-gpui`, or `$GITTERM_GPUI_CONFIG_DIR`
(`S/preview.rs:51-67`). Iced (`src/main.rs`) is retired from packaging (Stage 2)
but still compiled. An Iced row is done when its writer can reach only the
historical root and the agent-held source `.task-host.lock` stops it
(`src/main.rs:2076`), with a test.

### 1.1 Settings (`settings.json`, `profiles.json`, `agent-guidelines.json`)

| ID | Where | R/W/job | Today | Stage 4 destination |
|---|---|---|---|---|
| S1 | `C/desktop_store.rs:312-331`, `S/lib.rs:6342-6386` | R | GPUI Live loads settings.json from the desktop root on the desktop-store thread | Service snapshot (`HostSettings`) plus the device presentation record |
| S2 | `C/desktop_store.rs:771-785,800,1163-1185`; `C/settings.rs:25-120` | W | `edit_settings` key-splices settings.json on every edit, with no debounce | Shared groups go through `PatchHostSettings`; presentation fields go through `PatchPresentation` |
| S3 | `S/view_preferences.rs:16-46,94-99,145-158,278-296` | W | fonts, theme, log mirroring, `sidebar_width`, `console_height`, `console_expanded` | Theme, fonts and geometry are presentation. `terminal_log_mirroring_enabled` is a host settings group (owner) |
| S4 | `S/lib.rs:5750-5752,5772-5778,5798-5817` | W | chat width and font sizes (in Preview they go to layout) | Presentation |
| S5 | `S/lib.rs:2012-2014` | W | `console_expanded=true` on adding a bottom terminal | Presentation |
| S6 | `S/lib.rs:6560`, `S/theme.rs:134-150`, `S/view_preferences.rs:48-92` | R | apply theme and fonts; legacy `font_size` precedence; Live versus Preview geometry precedence | Seed transform at import; afterwards read from presentation |
| S7 | `S/workspace_config.rs:1205-1226` (`load_iced_settings`), read from `S/task_host_launch.rs:221,247,387,531,968,1580,3009`, `S/task_host.rs:2631`, `S/task_host_delegate.rs:100,804`, `S/task_host_panel.rs:125`, `S/task_host_watchdogs.rs:45`, `S/task_host_delivery.rs:166`, `S/task_host_runs.rs:72,735`, `S/chat.rs:853`, `S/chat/controls.rs:21`, `S/sessions.rs:1984`, `S/files_view.rs:164`, `S/lib.rs:348,352,852,869,5560` | R | raw, uncached file reads for presets, task limits, review, chat defaults, `show_hidden`, editor, STT, usage pricing and `needs_you` | `HostSettings` snapshot held in memory. `show_hidden` comes from presentation. Task-host reads move with 1(b) |
| S8 | `src/agentd/task_executor.rs:325-332` (callers :58,115,155,317,334,366,422,446) | R (agent) | raw read of desktop-root settings.json on each event | In-process `HostSettings` snapshot from the agent root |
| S9 | `src/agentd/pr_watch.rs:162-163` | R (agent) | `pr_watch.auto_tell` read from disk on each tick | Snapshot |
| S10 | `C/remote/phone/agent_host.rs:370-379` | R (agent) | phone chat defaults read from the desktop root | Snapshot (PHONE-DEFAULTS-HOST) |
| S11 | `C/task_host/create.rs:17-34`, `C/task_host/exec/runs.rs:630-643` | R (agent) | `task_worktree_root`; whole settings read per call | Snapshot |
| S12 | `src/agentd/server.rs:561-573` → `C/guidelines.rs:104,237` | R (agent) | `agent-guidelines.json` read from the desktop root on each Claude start | Host settings group `guidelines` |
| S13 | `C/desktop_store.rs:680-745`, `S/workspace_settings_sheet.rs:97` | R/W | guidelines enable and per-repo off, read-modify-write of agent-guidelines.json | `PatchHostSettings{guidelines}` (owner) |
| S14 | `C/workspace_settings.rs:61-68`, `C/desktop_store.rs:752`, `S/workspace_settings_sheet.rs:115,164` | R | `profiles.json`. Nothing writes it except the V5 import | Imported once into a read-only host settings group `profiles`. Applying a profile becomes an agent-side catalog patch by profile name |
| S15 | `src/config.rs:1586-1694`, `src/main.rs:10026-10040` and its edit sites, `:9306-9326` | R/W (Iced) | whole-file saves; instance carry-over on first launch | Historical, behind the fence. Carry-over logic is reused once by the import (§2.1) |
| S16 | `src/config_import.rs:102,177` | W (Iced) | V5 first-launch import copies `profiles.json`. settings.json is not among its items | Historical. Import consumes its result |

### 1.2 Session inventory and presentation

| ID | Where | R/W/job | Today | Stage 4 destination |
|---|---|---|---|---|
| I1 | `S/layout.rs:36-49,223-319,323-355`; `S/lib.rs:2558-2640,2811-2900` | R/W | `layout-<key>.json`: the dock tree, `regions`, and `terminal_sessions` written through the preview Writer thread | Dock tree and regions become a presentation shard per workspace. `terminal_sessions` is reconciled into catalog tabs at import. The GPUI layout writer is deleted for Live |
| I2 | `S/lib.rs:2673-2729` (`subscribe_dock`), `:3893-3910` (`update_regions`), `:4081-4092` (`finish_resize`), `:2433`, `:4843`; `S/sessions.rs:350-367`; `S/work_sidebar.rs:3910,3978,4029`; `S/agent_sidebar.rs:355`; `S/park.rs:490-496`; `S/git_view.rs:1662-1666`; `S/find_sidebar.rs:3691`; `S/task_panel.rs:3359,3582` | W | `save_layout` on each dock event, mouse-up, region change, tab close, park and task adoption | `PatchPresentation`, coalesced per shard at the settled boundary. Inventory facts (task IDs, session UID) are already catalog tab metadata (Stage 3); delete the layout copies |
| I3 | `S/lib.rs:453-461` | R | bottom geometry seeded from settings when no layout exists | Seed transform |
| I4 | `S/lib.rs:1800-1835` | W | `persist_live_selection` sends catalog `SelectWorkspace` for the active workspace and tab | Presentation global shard |
| I5 | `S/work_sidebar.rs:2124-2160`; `src/agentd/workspace_catalog/selection.rs:9-95` | W | `collapsed_issue_groups` stored in the shared catalog row | Presentation, keyed by workspace UID |
| I6 | `S/workspace_bar.rs:1664-1672`; `src/agentd/workspace_catalog/desktop_edits.rs:208-218` | W | `collapsed_repo_groups` stored in the shared catalog | Presentation, keyed by connection identity |
| I7 | `C/desktop_store/device_views.rs:20,29-39,183-188,404-440` | W | `remote-workspace-views.json` (remote view open state and selection) written on every catalog commit | Presentation, keyed by host ID and host workspace UID (HOST-OWNS-WORKSPACES) |
| I8 | `S/workspace_config.rs:53,64-74,158-215` | R/W | `workspace-identities.json` rename aliases and `local-workspaces.json` (Preview) | Aliases are consumed by the seed match and then retired. Preview uses its isolated service |
| I9 | `S/live.rs:27-44` | W | `live-source.json` | Import verifies it against `activation.source`. Deleted when Stage 4 activates (the handshake carries the source) |
| I10 | `S/lib.rs:1837-2030`; `S/remote_shell.rs:178-190,542,1368-1420`; `S/owner.rs:814,870,1014`; `S/remote_workspaces.rs:147,1893,2208` | W | tab and bottom-terminal edits through the Stage 3 catalog | Already agent-owned (Stage 3). Remove the `console_expanded` settings side write (S5) |
| I11 | `S/lifetime.rs:18-56,133-142`; `S/lib.rs:6379-6401,490-517` | job | quit barrier drains the desktop store (settings) and the preview writer (layout) | The barrier keeps only transport flush of pending presentation patches, with retry by receipt |
| I12 | `src/main.rs:10079-10101,10258,32535-32611` | W (Iced) | `workspaces.json` | Historical (Stage 3 fence) |

### 1.3 Connections

| ID | Where | R/W/job | Today | Stage 4 destination |
|---|---|---|---|---|
| C1 | `C/remote/config.rs:6-26,43-77` | schema/merge | `remote-agents.json` first; embedded `remote_agents` follows, first ID wins | Agent `connections.json`, same precedence at import |
| C2 | `C/remote/connect.rs:64-202`; `S/connect_form.rs:50-105,211-273` | W | connect form upsert; raw tokens go to `tokens/<id>.token` (0600); `env:`/`file:`/`keychain:` refs kept as typed | `UpsertConnection` (local owner). The agent stores the credential |
| C3 | `C/remote/token.rs:10-107`; `C/remote/client.rs:372-418` and per-RPC sites | R | the client resolves the token ref and sends the bearer on every RPC | Only the agent resolves. Clients use the connection relay (§3.3) |
| C4 | `S/remote_client.rs:281-306,353-356,629-640,704-718`; `S/remote_shell.rs:231-245,761-910`; `S/owner.rs:1171`; `S/workspace_bar.rs:84`; `S/folder_picker.rs:~291` | R/RPC | `read_remotes`, then a direct backend per call | `ListConnections` snapshot (redacted); calls go through the relay |
| C5 | `S/remote_workspaces.rs:875-890,894-960,1056-1140`; `S/remote_catalog.rs:206-262` | job | 3 s mirror poll; catalog watch with a 3 s reconnect | Unchanged cadence, now relayed. Stage 7 moves observation to the agent |
| C6 | `C/desktop_store/device_views.rs:279-303` | R/RPC | `commit_host_edits` re-reads remote-agents.json and opens a backend | Connection snapshot plus relay |
| C7 | `S/local_agent.rs:148-218` | R | synthetic local connection: `file:` token ref for the agent token, and the catalog owner token | Replaced by the device identity local-owner channel (part 1) |
| C8 | `src/config.rs:2084-2148`; `src/main.rs:10298-10337,21548-21575,22463-22515,17932-17950` | R/W (Iced) | `remotes.json` written on every workspace save; remote-agents.json writes | Historical |
| C9 | `src/config_import.rs:33,47-48` | W (Iced) | V5 import copies remotes and rewrites token refs | Historical |

The agent reads none of these today. Only the agent's own bearer
(`src/bin/gitterm-agent/main.rs:279-323`) and `mcp-tokens.json`
(`src/agentd/mcp_credentials.rs:10-21`) are agent-held. Neither GPUI nor Iced
has a way to delete a connection, and Stage 4 does not add one.

### 1.4 Work notes, issue titles, focus and review marks

| ID | Where | R/W/job | Today | Stage 4 destination |
|---|---|---|---|---|
| W1 | `S/work_background.rs:31-65`, `S/lib.rs:6521` | setup | notes root `~/Work`, disabled for an isolated config dir; `NotesWriter::authorize` | Agent `WorkJobs` with the same root and the same isolation rule mapped to the agent root (§6) |
| W2 | `S/work_background.rs:86-161` | job | 5 s loop running `next_job` serially | Agent scheduler that sleeps until the next due job |
| W3 | `C/work_notes.rs:24-32,151-179,494-806` | R/W (git) | probe; status every 60 s; commit after 10 min quiet; push with one rebase retry; ff-only sync every 15 min | Same code, run by the agent |
| W4 | `S/work_background.rs:169-184`, `S/park.rs:480` | trigger | park requests a commit | The agent's park transition (Stage 3 owns park) calls `request_commit` in-process |
| W5 | `S/work_background.rs:112-126` | shutdown | waits for an in-flight commit or push, flushes focus, saves the issue cache | Agent shutdown drain |
| W6 | `src/main.rs:2433-2452,16426-16451,15003-15006,24061,24961-24965`; `src/work_notes.rs` | job (Iced) | the same notes loop | Historical, fenced |
| T1 | `C/issues.rs:1-34,310-332,400-470,497-524,541-700` | schema/R/W/job | `issue-titles.json`; `linear` CLI rounds of at most 20 keys; fresh for 1 h, not-found retried after 24 h; whole-file atomic save | Agent `IssueTitles` store sharded by key prefix; same fetch code |
| T2 | `S/lib.rs:925-940`, `S/work_background.rs:206-342,411-435` | job | 5 s tick; keys from the active workspace's Work pane when shown; `try_lock` dedupe; 10 min failure backoff in memory | Interest-driven agent job: the union of subscribers' shown keys, one round host-wide |
| T3 | `S/data.rs:1419-1421`, `S/work_background.rs:245-257` | R | each sidebar load re-reads the cache | `WatchWork` snapshot and issue deltas |
| T4 | `src/work_issues.rs:19-200`, `src/main.rs:24961` | job (Iced) | the same poller | Historical |
| F1 | `S/work_background.rs:185-205,356-408`, `S/work_sidebar.rs:815-819,1053-1072` | R/W | `overview-focus.json` read-modify-write, keyed by folder | Presentation (device), keyed by workspace UID where uniquely matched |
| F2 | `src/workspace_overview.rs:64-72,133`, `src/main.rs:21482,30995-31012` | R/W (Iced) | focus picks | Historical |
| R1 | `C/review/viewed.rs:9-104`; `C/review/collect.rs:604-622,675-681` | schema/R/W | `review-viewed.json`, keyed checkout path → file → content ID, read-modify-write with no lock | Agent `ReviewMarks`, keyed by host, checkout identity, file and content ID |
| R2 | `S/content/session.rs:562-575,1120-1135`; `gpui/crates/review/src/view/aggregate.rs:114-117,181-183,232-268`; `gpui/crates/review/src/marks.rs:16,25` | R/W | toggle → `save_changes` runs synchronously on the UI thread (Live); Preview uses its own file | `PatchReviewMarks` off the UI thread; load from `GetReviewMarks` |
| R3 | `src/main.rs:17585-17597,17644-17647` | W (Iced) | synchronous save | Historical |

Measure done against the IDs: every non-Iced row is deleted from the client or
re-pointed to the listed service, with its slice's test. Every Iced row is
covered by the fence test.

## 2. One-time import

There are four independent handoffs, one per source group. Each has its own
receipt (Store handoff: "one move per store").

| Handoff | Sources | Destination (agent root) |
|---|---|---|
| **D: desktop state** | Desktop root: `settings.json`, `profiles.json`, `agent-guidelines.json`, `overview-focus.json`; newest `instance-*/config.json` (only when settings.json is missing). GPUI root: `layout-*.json`, `workspace-identities.json`, `remote-workspace-views.json`, `live-source.json` (verified, not imported). Agent catalog: the selection fields `active_workspace`, `active_tab`, `collapsed_issue_groups`, `collapsed_repo_groups` | `host-settings.json`; `presentation-seed/` (unclaimed); catalog tab additions for orphan layout terminals |
| **N: connections** | Desktop root `remote-agents.json`, `remotes.json`, `tokens/*.token`; catalog document top-level `remote_agents`, `remote_sessions` and `workspaces[].remote_session` (already in the agent) | `connections.json`, `connection-credentials/` (0700 directory, 0600 files) |
| **K: Work cache** | Desktop root `issue-titles.json` | `issue-titles/<PREFIX>.json` |
| **V: review marks** | Desktop root `review-viewed.json` (never the Preview copy) | `review-marks/<checkout-key>.json` |

### 2.1 Fields and unknown data

- **Imports work on the raw JSON tree, not on the typed structs.**
  `RemoteAgentConfig`, `CachedIssue`, the viewed marks and the layout structs
  have no `#[serde(flatten)]` extras. Each destination record keeps a
  per-object `extra` map, in the same object, for keys the import does not
  classify. Unknown keys are never projected to snapshots (device identity
  design).
- **settings.json split.** Use the field table in the device identity design,
  §"Inventory of the three mixed sources":
  - Presentation keys go to the seed: fonts including the legacy scalar,
    `theme`, `chat_width`, `sidebar_width`, `show_hidden`, `console_height`,
    `console_expanded` and `chat.last`.
  - Everything else goes to `host-settings.json` grouped by top-level key. That
    covers `chat` minus `last`, `editor`, `agent_presets`, `quick_commands`,
    `task_worktree_root` (keeping the omitted root-relative default),
    `max_concurrent_local_tasks`, `review`, `policy`, `usage`,
    `notifications`, `pr_watch`, `delegations`, `work_notes`, `stt_enabled`
    (keeping field presence), `stt_model_path`, `scrollback_lines` and
    `terminal_log_mirroring_enabled`.
  - Unknown top-level keys and nested unknowns go to `extra` on their group.
  - Keep the exact source bytes as `stage4-sources/<sha256>.json` (0600).
  - If settings.json is missing, apply Iced's carry-over (`CARRY_OVER_KEYS`,
    `src/config.rs:1564,1627-1694`) from the newest instance config, else
    defaults. Record which path was taken in the receipt.
  - A malformed settings.json blocks handoff D with the parse location.
    Matching today's "refused, never overwritten" rule
    (`C/desktop_store.rs:988-1036`), it is never defaulted.
- **Guidelines and profiles.** `agent-guidelines.json` (`enabled`, `off_repos`)
  becomes group `guidelines`. `profiles.json` becomes read-only group
  `profiles`, preserving names and env maps exactly.
- **Layout.**
  - Validate `version`.
  - Map each `layout-<key>.json` to a workspace UID through the old key, then
    rename aliases (`workspace-identities.json`), then a unique match against
    the catalog (device identity §"One handoff" step 3).
  - The dock tree, sizes and `regions` go to the seed's per-workspace shard.
  - `terminal_sessions` entries are reconciled:
    - an entry whose `session_uid` is already a catalog tab is dropped, as
      `S/lib.rs:2874-2882` does today;
    - other entries become catalog tab descriptors through the Stage 3 writer
      as one ordered `EditDesktopTabs` intent with the handoff ID. That
      covers `cwd`, `startup_command`, `task_id`, `task_session_id`,
      `session_uid` and `chat_session_id`, and the bottom flag comes from
      dock membership;
    - the numeric `id` is only a join key for pane references.
  - Nothing launches.
  - Unmatched or ambiguous files are kept whole in `presentation-seed/recovery/`.
- **Selection and views.**
  - Catalog selection fields become seed globals by UID, using the imported
    order.
  - `remote-workspace-views.json` rows become seed entries keyed by host ID
    and host workspace UID.
  - `overview-focus.json` folder keys are resolved by unique checkout match;
    the rest go to recovery.
  - The catalog keeps its selection fields as they are (Stage 3 clients still
    write them). New clients neither read nor write them.
- **Connections.**
  - Use remote-agents.json first, then embedded rows, first ID winning
    (`C/remote/config.rs:64-77`).
  - Keep `id`, `name`, `endpoint`, `shell_command`, `session_commands`,
    `remote_sessions` and `remote_session` exactly, including the
    `identity_file` path.
  - Credentials:
    - `file:` refs under the desktop `tokens/` directory are copied into
      `connection-credentials/<id>` and the ref is rewritten to the agent copy.
      The source is left untouched.
    - `file:` refs elsewhere and `keychain:` refs stay refs. The agent resolves
      them, subject to the launchd Keychain check in §7.
    - `env:` refs cannot be resolved by a launchd agent. See decision §7.2.
  - Pinned host identity, mirror references and credential scope are copied
    as they are.
- **Issue cache.**
  - Shard by key prefix: the part before `-`, or `_` for keys without one.
  - Keep every `CachedIssue` field and `prefixes`. Failures were never
    persisted, so there is no error metadata to import (`C/issues.rs:310-332`).
- **Review marks.** Resolve each checkout path key to a canonical path and the
  admitted catalog checkout on this host. Marks for unmatched paths, which
  includes remote-host paths on a laptop, go to `review-marks/recovery.json`
  and to decision §7.4.

### 2.2 Backup, atomicity and the fence against old writers

- **Writer lock.** Every handoff runs on the agent's Stage 4 writer under
  `StateLock::acquire_named_in_existing_root(agent, ".stage4-state.lock")`.
  It runs on a blocking thread and holds no catalog or registry lock while
  waiting.
- **Desktop root fence.** Acquire the source `.task-host.lock` before the final
  read. Hold it through activation, and keep holding it while the agent
  serves the activated stores (device identity §"Activation fence"). If the
  1(b) task host already holds that lock in the agent process, share its
  handle. Never open the lock file a second time in the same process.
- **What the fence stops.** Iced fails with its existing busy-lock error. A
  Stage 3 GPUI is refused at the local handshake by the raised protocol floor
  (device identity, "Old client after activation"). It never opens its
  desktop store, so it cannot write settings.json.
- **GPUI root fence.** The new GPUI holds its own lifetime lock on the GPUI
  root (`S/lifetime.rs:70-79`). A Stage 4 GPUI build has no Live layout writer
  (the guard in §5 enforces this). Before mounting, it sends
  `ActivateDesktopState` with:
  - its canonical GPUI root;
  - the file list with size, mtime and SHA-256, read under its held lease.

  The agent reads the same files itself and requires identical digests. The
  requester's held lease stops any other GPUI, and no other program writes
  that root. A digest mismatch is a retryable conflict.
- **Backup.** Exact source bytes go to `stage4-sources/<sha256>.json` (0600)
  for every imported file, with size, mtime and SHA-256 in the receipt.
  Sources stay in place as historical data. The Stage 3 Live backup is not
  reused: settings.json and layouts have changed since then. Byte copies
  replace a second full-tree copy.
- **Atomic activation per handoff.**
  1. Write all destination files into `stage4-staging/<handoff>-<id>/`, then
     fsync.
  2. Write the receipt as `{handoff, id, source identity (dev, inode), file
     fingerprints, state: "staged"}`.
  3. Rename the staging directory into place (one directory rename on the
     same volume), sync the parent, and replace the receipt with `"active"`.
  4. For D, apply the catalog tab additions as one Stage 3 intent keyed by
     the handoff ID before step 3. The receipt records the catalog receipt.

  Readers use a store only when its receipt is `active`. A crash before
  step 3 leaves the store inactive, and a retry resumes from the receipt.
  Source and destination roots must be separate, with no symlink or alias
  (`state_lock::separate_agent_root`, as Stage 3 does).
- **Seed claim** follows device identity step 4. The first verified Live local
  GPUI device on this installation claims `presentation-seed/` on its first
  `GetPresentation`. The claim marker, device shards and receipt commit
  together, and a concurrent claimant gets defaults.

### 2.3 Second run

- An `active` receipt for the same canonical source returns that receipt
  without reading the historical files (Stage 3 pattern).
- A different source is refused, and so is a receipt in an unknown state.
- A `staged` receipt resumes.
- Changes to historical files after activation never re-import. The agent
  reports divergence once per start, as Stage 3 does for the catalog source
  (`src/agentd/workspace_catalog/import.rs:240-252`). There is no `--replace` mode; this plan does not add
  one.
- A consumed seed stays consumed through revocation, reinstall and rebind.

### 2.4 Reuse of Stage 3 activation and device identity

- The source root comes only from the active catalog receipt
  (`workspace_catalog::Activation.source`). Stage 4 refuses to run before
  catalog activation, so the root and its identity are already verified.
  `live-source.json` is checked against it, never trusted.
- Reuse these Stage 3 helpers:
  - `iced_retirement` source checks;
  - `verify_source_identity`;
  - the `read_legacy_document`-style fingerprinting;
  - the `disk::persist`/`sync_root` atomics;
  - the source-copy convention.

  Move the generic ones from `src/agentd/workspace_catalog/{import,disk}.rs`
  into `src/agentd/state_handoff.rs`.
- **Triggers.**
  - The new GPUI's first local-owner handshake triggers D, N, K and V in that
    order. GPUI shows "Moving settings" with retry, as Stage 3 shows "Moving
    workspaces".
  - Headless hosts run `gitterm-v6-agent state-activate [--gpui-root PATH]`.
    Without a GPUI root, D imports desktop-root files only and keeps an empty
    seed.
  - Device identity supplies the local-owner TLS channel, the installation
    binding check and the seed-claim rules. Stage 4 adds no admission code.

## 3. Wire contract

All changes are additive. There are new services and messages in
`proto/gitterm/agent/v6/agent.proto`, and no existing field, number or RPC
changes. An old client never calls the new RPCs. Old phones and old remote
Macs (shared bearer) keep every RPC they use today. An old local GPUI after
handoff D gets the device identity upgrade diagnostic (§6.1).

### 3.1 Services and capabilities

Each capability is advertised in `HandshakeResponse.capabilities` only while
its store is active. Clients send `gitterm-stage4: v1`, following the catalog
`REQUEST_CAPABILITY` pattern.

| Service (capability) | RPCs |
|---|---|
| `HostSettings` (`host_settings_v1`) | `Get` → `{revision, groups: map<name, {revision, json}>}`; `Patch{request_id, [{group, expected_revision, json}]}` → receipt; `Watch{from_revision, groups[]}` → snapshot, then ordered group deltas or `reset` |
| `DevicePresentation` (`device_presentation_v1`, from the device identity design) | `Get` (self only; performs the seed claim); `Patch{request_id, shard, expected_revision, fields}`; `Watch` (self) |
| `Connections` (`connections_v1`) | `List` → redacted rows; `Upsert{request_id, row, credential?}`; `Test{id}`, where the agent runs the handshake and returns a redacted result; `Watch` → row deltas |
| Connection relay (`connection_relay_v1`) | Not a new RPC set. A local-owner call to the agent carrying `gitterm-connection: <id>` is forwarded as is to that connection's endpoint, and the agent adds the bearer (§3.3) |
| `Work` (`work_v1`) | `Watch{interest_keys[]}` → snapshot of notes status and the interesting issues, then deltas; `SetInterest{stream_id, keys[]}` |
| `ReviewMarks` (`review_marks_v1`) | `Get{checkout}`; `Patch{request_id, checkout, [{file, previous_id, next_id or clear}]}`; `Watch{checkout}` |
| Activation (`stage4_activation_v1`) | `ActivateDesktopState{gpui_root, files[]}`; `ActivateStore{handoff}` → receipt |

Rules that apply to every service:

- Every mutation carries a principal-scoped `request_id`. A retry with the
  same ID returns the original receipt, including after reconnect.
- `expected_revision` mismatches return `Aborted` with the current group or
  shard so the client can reconcile.
- Streams follow the Store handoff rule: a scoped snapshot, ordered deltas
  with a cursor, and an explicit reset on a gap. Queues are bounded at 256
  events per stream, and only replaceable state (settings group, shard,
  issue row) coalesces. Durable receipts keep their identity.

### 3.2 Authorization per principal

| Operation | Local owner (verified device and owner proof) | Local device without owner proof | Shared bearer (another Mac), loopback or remote | Paired phone |
|---|---|---|---|---|
| HostSettings Get/Watch | yes, full (credentials redacted) | no | no (no settings wire today) | no |
| HostSettings Patch, Activation | yes | no | no | no |
| DevicePresentation (self) | yes | yes (its own record) | no | no (later: own pairing ID, DEVICE-IDENTITY decision 4) |
| Connections List/Watch | yes, redacted | no | no | no |
| Connections Upsert/Test, relay | yes | no | no; a relay cannot be chained | no |
| Work Watch/SetInterest | yes | yes (read) | no | no |
| ReviewMarks Get/Watch/Patch | yes | yes | yes, only for checkouts admitted in this host's catalog (canonical containment, symlink escape refused) | no |

Agent-internal consumers (S8–S12, phone chat defaults) read the in-process
snapshot. That is not wire access, so PHONE-DEFAULTS-HOST holds with no phone
grant. Tool calls that edit settings indirectly must come from a local-owner
caller. An MCP credential carries no settings, connection or presentation
authority.

### 3.3 Credentials and the relay

- The agent stores credentials. `List`, snapshots, logs and errors carry only
  `{credential_kind, present, last_verified_at}`.
- `Upsert` accepts raw token material only on the local-owner TLS channel. The
  agent writes it to `connection-credentials/<id>` with `create_new`, 0600 and
  an atomic replace, as `C/remote/connect.rs:170-202` does today.
- The relay replaces C3 to C6. In `C/remote/client.rs`, `RemoteAgentBackend`
  gains a relay endpoint mode: connect to the local agent with
  `gitterm-connection: <id>` and no bearer. RPC code is unchanged.
- The agent's relay layer authorizes the local owner, resolves the credential,
  opens or reuses one channel per connection, and forwards unary and
  streaming calls. Streams pass through under HTTP/2 flow control, with no
  extra buffering.
- The remote host still sees the shared-bearer principal. Ephemeral grants
  are not available, because remote agents have only the shared bearer.

## 4. R4 budgets

Realistic size: 70 panes, about 40 workspaces, a 10,000-event chat, thousands
of chats, about 500 cached issues, and 40 checkouts with up to 300 marks each.

| Path | Per-event work | Write size | Fan-out |
|---|---|---|---|
| Chat or terminal event | Zero settings, presentation, Work or marks work. No store is touched per event | 0 | 0 |
| Settings patch (human-paced) | One writer job off the async runtime. Key-splice only the changed top-level groups (`save_desktop_to_keeping` reused), then an atomic replace | file is about 6 KB; bytes of unchanged groups are kept; at most 16 KB, refused above 64 KB | One group delta to `HostSettings.Watch` subscribers filtered by group (1–3 local clients). In-process consumers get an `Arc` snapshot swap. Task launch reads the snapshot with no file I/O, replacing today's per-call read and parse (S7, S8, S11) |
| Presentation | Resize frames, scroll and hover stay in memory. A patch is sent at mouse-up, a settled dock event or a selection change, coalesced per shard over 250 ms | one shard: `global.json` (about 4 KB) or `ws-<uid>.json` (about 2–8 KB). Never all workspaces | Only that device's own stream; the echo is suppressed by request ID. Selection no longer rewrites the catalog document (today `SelectWorkspace` rewrites all of `workspace-catalog.json` per tab switch) |
| Connections | Rare owner edits | `connections.json` at most 16 KB | One row delta to local-owner watchers |
| Relay | One extra loopback hop per call, and one cached channel per connection | 0 | Bounded at 64 concurrent relayed streams per device. The 3 s mirror poll cost is unchanged until Stage 7 |
| Notes | One host-wide scheduler, not per client. It sleeps until the next due job: status 60 s, quiet commit 10 min, push or sync 15 min. Today's 5 s wake loop is removed | git only | A delta only when the notes status text changes |
| Issue titles | One round in flight host-wide, deduplicated across clients. At most 20 due keys from the union of interest sets, with 10 min failure backoff in memory and freshness 1 h / 24 h. With all keys fresh: no CLI call and no timer tick until the earliest due time | only the touched prefix shards (typically 1–2, about 10–40 KB each) | Each changed issue goes only to streams whose interest contains it. No per-pane or per-chat polling |
| Review mark toggle | Writer job off the UI thread (today it runs synchronously on the GPUI UI thread, R2) | one checkout shard, at most 300 marks, about 30 KB | Watchers of that checkout only |
| Theme change | One presentation patch | global shard | Redraws affected visible UI. Hidden views defer to the next show |

**Idle budget.** Run the unchanged
`idle_redraw_tests::big_workspace_attention_pulse_budget` after slices 2, 4
and 5. Add a Stage 4 assertion to the same fixture: zero presentation or
settings writes and zero Work deltas during the ten idle seconds.

**Store writes.** Each store has one bounded writer queue (1,024 jobs) on a
dedicated blocking thread, and each batch parses or serializes at most one
shard. No lock is held across I/O.

## 5. Slices, in order

Each slice is one PR that is correct on its own. A slice that activates a store
also includes, in the same PR:

- the client cutover;
- deletion of the old writer;
- a guard in `tests/stage4_state_guard.rs`, modelled on
  `tests/workspace_catalog_guard.rs`, that fails on production use of the
  deleted writers' symbols or file names outside import code.

Every regression test listed must fail when its slice is reverted. Record that
failure against the parent commit.

| # | Slice | Contents | Regression tests (fail on revert) |
|---|---|---|---|
| 0 | Rebase and re-verify | Precondition check (top). Doc-only update of the line references in this plan | n/a |
| 1 | Contracts and store kernel (dormant) | Proto services and messages; `src/agentd/state_handoff.rs` (helpers moved from Stage 3, behaviour unchanged); store writer, sharded record files, `extra` preservation, receipts. Nothing advertised or reachable | `stage4_proto_additive`: an old `HandshakeResponse` and every pre-existing RPC fixture decode unchanged against the new descriptor. `store_preserves_unknown`: raw JSON with unknown keys round-trips through load, patch and save. `shard_write_bounded`: one settings group patch writes only `host-settings.json` and keeps untouched group bytes. Stage 3 import tests still pass after the helper move |
| 2 | Desktop state: settings, presentation, inventory (handoff D) | Agent: import D, `HostSettings`, `DevicePresentation` (part 2 of device identity), seed claim, activation RPC and CLI, agent consumers S8–S12 on the snapshot, park → presentation. GPUI: S1–S7 and I1–I9 on the service, "Moving settings" state, the Live layout writer and `desktop_store` settings writer deleted, `load_iced_settings` replaced by the snapshot, the `console_expanded` side write removed, Preview on its isolated service or memory transport. Guard: no GPUI symbol for `edit_settings`, `save_view_preferences`, `LayoutStore::save_async`, `save_global_geometry`, `remember_live_source`, the `DeviceViews` writer, or the file names `settings.json`, `layout-`, `remote-workspace-views.json` and `overview-focus.json` | `import_d_split`: a fixture with all settings fields, legacy scalar and split fonts, an unknown key, conflicting layout and settings geometry (Live precedence keeps settings; isolated Preview keeps the newest divider), an orphan layout terminal (one catalog tab added, zero launches) and an ambiguous layout (kept in recovery). `import_d_second_run_noop`: byte-identical stores, with no historical read after activation (the source directory is made unreadable). `import_d_interrupted` at staged and at after-rename. `old_writers_fenced`: Iced against the source root gets busy, and a Stage 3 GPUI handshake is refused while connected and when new, with the active store unchanged. `agent_reads_active_settings`: after activation, editing historical settings.json changes no task launch or phone default. `two_devices_independent`: two enrolled local devices patch geometry independently, and a cross-device selector is denied. `settings_principals`: shared bearer (loopback and remote), phone and owner-token-only callers are denied Patch, with the local owner as positive control. `presentation_no_write_on_resize`: 1,000 resize frames give 0 writes, and mouse-up gives 1 shard write. `settled_selection_skips_catalog`: a tab switch leaves the catalog revision unchanged. Idle budget plus the Stage 4 assertion |
| 3 | Connections and relay (handoff N) | Agent: import N, `Connections`, credential store, relay layer. Core: `RemoteAgentBackend` relay mode; `resolve_token_ref` reachable only from agent code. GPUI: connect form → `Upsert` and `Test`; `read_remotes` → snapshot; all remote calls (C4–C7) through the relay; `save_remote_connect` and `write_remote_agent_token` unused by the client. Guard: no GPUI path to `remote::token`, `connect::save_*`, `remote-agents.json`, `remotes.json` or `tokens/` | `import_n_precedence`: remote-agents.json beats an embedded row with the same ID, and unknown row keys are kept. `credential_copied_not_moved`: the agent copy is 0600 and the source is untouched. `list_is_redacted`: no token bytes in List, Watch, errors or logs (a scan of captured output). `relay_owner_only`: owner succeeds; shared bearer, phone, device-without-owner-proof and chained relay are denied. `relay_streams`: catalog watch and terminal attach pass through for 60 s with ordered frames. `missing_endpoint`: an unreachable or replaced endpoint gives a redacted error and the row is kept. `gpui_never_reads_token`: a GPUI fixture with the token file unreadable still connects via the relay |
| 4 | Work notes and issue titles (handoff K) | Agent: `WorkJobs` scheduler (`C/work_notes.rs` unchanged), park-triggered commit inside the Stage 3 park transition, `IssueTitles` sharded store and interest-driven rounds, shutdown drain. GPUI: `work_background.rs` scheduler, notes writer and issue poller deleted; the Work sidebar uses `Work.Watch` and sends shown keys on `SetInterest`; focus picks use presentation (from slice 2). Before agent writes are enabled: verify Iced is fenced (slice 2 lock) and no Stage 3 GPUI is running (handshake floor). Guard: no GPUI use of `NotesWriter`, `work_notes::run`, `issues::fetch_round`, `issues::save` or `issue-titles.json` | `notes_headless`: with no client connected, a dirty `~/Work` fixture (temporary root and bare remote) commits after the quiet period and pushes. `park_commits`: parking a workspace under the notes root requests a commit in-process. `notes_conflict_kept`: a rebase conflict surfaces the existing message and never force-pushes. `issue_dedupe_across_clients`: two watchers with overlapping keys give one round and one CLI invocation per key (stub CLI). `issue_fanout_scoped`: a changed issue reaches only streams interested in it. `issue_failure_backoff`: a failed key is not retried within 10 min. `import_k_prefix_shards`: the import fixture with 500 issues round-trips, and a 20-key round rewrites only the touched shards. `idle_no_cli`: all-fresh keys over 10 idle minutes (paused clock) give zero CLI calls and zero wakes before the earliest due time |
| 5 | Review marks (handoff V) | Agent: import V, `ReviewMarks` with checkout-scoped shards and containment checks. GPUI: `shared_marks_writer` and `marks::load_merged` for Live → service; the toggle saves asynchronously and keeps content-change invalidation (`C/review/collect.rs:604-622`). Guard: no GPUI use of `ViewedMarks::save*` or `review-viewed.json` | `import_v_checkout_keyed`: two checkouts, one deleted file and one submodule keep their content IDs; an unmatched path goes to recovery. `marks_toggle_off_ui_thread`: the GPUI toggle does no file I/O on the UI thread (an I/O probe in the test host). `marks_shared_across_devices`: device A's mark is visible to device B on the same checkout and not on another checkout. `marks_bearer_containment`: shared bearer denied for an unrelated root, a symlink escape and another host's checkout. `content_change_invalidates`: an edited file shows unviewed |
| 6 | Audit | A trace of startup, ordinary use, reconnect, quit, agent down, agent outdated and agent restarted, against isolated roots (`GITTERM_V6_CONFIG_DIR`, `GITTERM_V6_AGENT_CONFIG_DIR`, `GITTERM_GPUI_CONFIG_DIR`). Assert zero client writes under any of the Stage 4 file names, with a negative control (re-enable one deleted writer in a test build, and the trace must catch it). Re-run the idle budget. Tick the Done checklist rows for settings, layout, other desktop state and Work background work | `stage4_trace_client_writes` (with the negative control). Full guard file |

Verification for every slice: `scripts/cargo.sh` (niced), one shared target
directory, and these commands with real exit codes:

- root `cargo test`;
- the GPUI shell suite;
- `cargo fmt -- --check` for both workspaces;
- Clippy with and without `excalidraw`;
- `scripts/check-gpui-deps.sh`.

**Agent down** (from slice 2 onward):

- Views keep resizing, switching mounted panes and using their in-memory
  presentation.
- Settings, connection and Work changes are disabled with an actionable
  status.
- Pending presentation patches are kept in memory and replayed by request ID
  on reconnect.
- Device auth denial clears the cached projection.

## 6. Behaviour changes versus v6

Each change below is required by the master plan or the device identity
design. Nothing else changes.

1. **An old local desktop after handoff D.** A previous GPUI build shows
   "Update app", including while the agent is down, through the launcher's
   receipt check. A directly launched Iced gets its existing busy-lock error.
   This comes from the device identity activation fence and Stage 3 note (3).
2. **Edits need the agent.** Settings, connection and Work note changes are
   unavailable while the agent is down. v6 wrote files directly. This comes
   from AGENT-ONLY and the master plan's "Durability, connection edits and
   Work changes require the service".
3. **Work notes run headless.** Commit, push and sync of `~/Work` continue with
   no client open. v6 ran them only while the app was open. This comes from
   "Headless Work jobs run without a viewer". The isolation rule is kept: an
   overridden agent root (`GITTERM_V6_AGENT_CONFIG_DIR`) disables commits, as
   an overridden desktop root did (`S/work_background.rs:33-37`).
4. **Review marks are host-scoped.** They are stored on the owning agent and
   shared by its authorized devices. On a single-Mac setup nothing visible
   changes. Marks a laptop held for a mini checkout move to the mini
   (decision §7.4).
5. **Presentation is per device.** Geometry, selection and focus are per
   enrolled device, so two desktops on one host no longer share a layout. v6
   had one desktop per host, so there is no visible change.
6. **Preview** uses its isolated service, or memory in fixtures. It no longer
   writes `layout-*.json`, `local-workspaces.json` or its own
   `review-viewed.json`.

Kept as v6 (no change):

- issue keys are fetched only when shown;
- the failure backoff stays in memory;
- the commit debounce and cadences;
- connection identity: the ID and endpoint cannot change;
- there is still no delete-connection action;
- phone chat defaults come from the host;
- phones and shared-bearer Macs have no settings access.

## 7. Owner decisions still open (recommendation first)

1. **Where connection credentials live.** Recommended: the agent copies desktop
   `tokens/` files into its own root at import and stores future pasted tokens
   there. `keychain:` refs stay refs, resolved by the agent. Alternative: keep
   pointing at the desktop `tokens/` files, which leaves credentials in a
   client-writable historical root. Before slice 3, verify the launchd agent's
   Keychain access for `keychain:` refs. The Stage 1 spike listed this as
   still to verify. If access fails, the row shows "re-enter token".
2. **`env:` token refs.** A launchd agent has no GUI environment. Recommended:
   at import, GPUI resolves the variable once and sends the value over the
   local-owner channel, with an owner confirmation, to be stored as an agent
   credential file. The row is marked "needs re-entry" if the variable is
   unset. Alternative: refuse such rows until re-entered.
3. **Headless Work notes.** Recommended: yes, run them with no client open, as
   the master plan requires. Alternative: run them only while at least one
   local client is connected, which keeps v6 timing but contradicts "Headless
   Work jobs run without a viewer".
4. **A laptop's marks for another host's checkouts.** Recommended: at handoff V,
   the laptop pushes those marks to the owning host with
   `ReviewMarks.Patch` under the shared bearer, keyed by host workspace and
   checkout, with the import ID as `request_id`. An offline host stays
   pending in the receipt and is retried on the next connect. Alternative:
   keep them in laptop recovery only, which loses viewed state for remote
   reviews.
5. **Profiles stay read-only.** Recommended: import `profiles.json` as a
   read-only group and add no profile editor, matching v6, where only the V5
   import writes it. Alternative: an owner-only editor, which is new scope.
6. **Selection fields left in the Stage 3 catalog.** Recommended: freeze them
   after handoff D (seed source only) and remove them in the Stage 6 store
   cleanup, once no Stage 3 client can connect. Alternative: delete them at
   handoff D, which breaks a rolled-back Stage 3 GPUI that is still allowed
   to show its "Update" state.

Skipped as out of scope:

- a `--replace` re-import mode;
- delete-connection;
- remote desktop enrollment (deferred by the device identity design);
- moving remote observation (Stage 7);
- PR and phone-delivery settings consumers (Stage 6);
- STT consumption (Stage 9).
