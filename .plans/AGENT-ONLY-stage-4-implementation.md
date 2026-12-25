# TRU-150 · Stage 4 implementation: settings, session inventory, connections and Work

The source of record is Stage 4 of the agent-only master plan
(`AGENT-ONLY-master-plan.md` at `dcf7b315`), including its Principal model,
Store handoff and Done checklist. This plan also builds on:

- the device identity design (`AGENT-ONLY-device-identity.md`, final `3e4cee7e`)
  and its part 1 build (`f3cb0922`, branch
  `task/TRU-150-agent-only-stage-4-prerequisite-device-identity`);
- the Stage 3 plan in this tree (`.plans/AGENT-ONLY-stage-3-implementation.md`);
- the owner decisions HOST-OWNS-WORKSPACES, HOST-OWNS-TABS, DEVICE-IDENTITY,
  AGENT-ONLY, AGENT-OWNS-ALL, IPHONE-DICTATION, PHONE-DEFAULTS-HOST,
  CATALOG-PRINCIPALS and MACS-EDIT-EACH-OTHER.

This plan does not restate those documents.

**Revision 2** applies the plan review (PROCEED WITH CHANGES) and records the
§7 owner decisions as decided. **Revision 3** applies the re-check (PROCEED
WITH CHANGES, small fixes): host pinning is deferred, and the outbox, floor
file, relay, header allowlist, handoff P, Keychain and cutover rules are
tightened.

**Line references.** Rows from the first revision are pinned to `b5564416`.
References added in revision 2 are pinned to `4983e0e0` (`b5564416` with
`origin/v6` at `3a4208fc` merged in). Slice 0 re-pins every reference.
Implementation starts only after these are on `v6`:

- Stage 3 (its branch is at `4983e0e0` or later);
- 1(b), 1(c) and 1(d). 1(c) is on `v6` (`3a4208fc`). 1(b) and 1(d) are not
  ancestors of `4983e0e0`;
- device identity part 1 (verified admission, the local-owner TLS proof and
  the installation ID). The activation fence is built here, in slice 2.

**Precondition check, slice 0.**

- Merge `origin/v6` into the Stage 4 branch. Never rebase (repo rule).
- Pin against the Stage 3 branch head as it is when slice 0 runs.
- Confirm the 1(b) agent owns tasks and that 1(d) terminals are agent PTYs.
- Confirm `Handshake` carries `installation_id`, and that the local-owner path
  is the mutual-proof TLS listener.
- Record any changed rows of the inventory below in the PR.

**Slice 0 record (build branch `task/TRU-150-agent-only-stage-4-build-settings-and-work-in-th`).**

- Base: the Stage 3 branch head `ffdb2183`, which already contains 1(b),
  1(c), 1(d) and `origin/v6` at `3a4208fc` (nothing on `v6` is missing).
  Device identity part 1 (`9e6078d9`) is merged in `4fd137da`.
- Confirmed: the agent owns tasks (1(b), `AgentTaskHost` in the agent);
  terminals are agent PTYs (1(d)); `HandshakeResponse.installation_id`
  exists; the local-owner path is the mutual-proof TLS listener
  (`src/agentd/local_owner_server.rs`).
- Changed row, C7 and §3.2: part 1 is agent-side only. GPUI does not yet
  connect over the local-owner listener, enroll a device or keep a device
  secret (no `local_owner::channel` or `DesktopIdentityClient` caller in
  `gpui/` or `crates/gitterm-core`). The GPUI half of enrollment (connect
  through the proof, enroll, keep the secret in the Keychain under the
  installation ID, send `x-gitterm-device`) is therefore part of slice 2.
- Line references below are still pinned to `b5564416` and `4983e0e0`;
  each slice re-checks the rows it changes against the build branch.

**Slice 1–2 record (same branch).**

- Slice 1 (`cac60057`): contracts and the store kernel, dormant.
- Slice 2 part A (`09d1f7a1`): handoff D, the host settings store and the
  agent readers (S8–S12, S17) on the agent's snapshot through
  `gitterm_core::host_view`.
- Slice 2 part B (`43e57681`): handoff P, device presentation (seed claim), the
  HostSettings, DevicePresentation and Stage4Activation services on the
  local-owner listener, server start and resume, and
  `gitterm-v6-agent state-activate [--gpui-root PATH --yes]`.
- Decisions taken while building (each is in its commit message):
  - Store layout: `stage4-d/` (`host-settings.json`,
    `presentation-desktop.json` = §2.1's `presentation-parts/desktop.json`,
    `recovery-focus.json`), `stage4-p/` (`presentation-seed/` with the
    shards and its `host-tab-imports/` and `recovery/`, plus
    `catalog-tabs.json`),
    `stage4-presentation/<device>/` (shards, `seed-claim.json` in the
    claimant's), `stage4-sources/<sha256>.json`, staging under
    `stage4-staging/<handoff>-<id>/`. Every store directory has its own
    `.stage4-store.lock`, so the atomic writes stay inside a locked root.
  - P's local orphan terminals go through `ImportLegacyTabs` (one intent
    per workspace, `import_id` = the handoff ID), not `EditDesktopTabs`,
    which carries neither `startup_command` nor the bottom flag.
  - "Unique match" for a layout file not matched by key or alias: every
    saved terminal's cwd lies inside exactly one local workspace's
    checkouts. Files with no terminals, or matching several, go to
    recovery, as does a second file for the same workspace.
  - Resume publishes the agent's settings before taking the desktop
    fence. If an old desktop still holds the root, that is logged and the
    agent keeps serving its own settings; it never falls back to the
    historical files. With a handoff active and the Stage 4 stores
    unusable, the agent refuses to start.
  - The catalog's legacy-writer scan ignores the agent's own PID (the
    agent holds the desktop lock as its fence from D).
  - `ActivateDesktopStateRequest.confirmed` (field 3) tells an
    owner-confirmed `--gpui-root` apart from a GPUI's own root.
- **Not built yet (slice 2 part C, the GPUI cutover).** Until it lands,
  `CLIENT_STORES` stays empty, so running `state-activate` makes the
  current GPUI show "Update app". Nothing else triggers a handoff.
  Part C needs:
  1. GPUI half of enrollment: dial `local-owner-addr` with the agent-root
     `token` through `local_owner::channel`, check `installation_id`,
     enroll (`DesktopIdentity.EnrollDevice`, retried with the same request
     ID), keep the secret in the Keychain under the installation ID, and
     send `x-gitterm-device` on every Stage 4 call. A second, separate
     channel from the existing bearer one; nothing on the bearer path
     changes.
  2. `CLIENT_STORES = ["d", "p"]`, sent on both handshakes. First proven
     handshake: `ActivateDesktopState{gpui_root}` and a "Moving settings"
     window with retry, modelled on `live_catalog_startup.rs`
     (MovingWorkspaces). Launcher: `stage4::launcher_check`.
  3. Settings: S1–S7 and S17 read one `HostSettings` snapshot held in
     memory and updated from `Watch`; edits go through `Patch` (owner
     groups) or presentation; picks through `RememberChatPick`. Delete
     `desktop_store::edit_settings` use from GPUI, `save_view_preferences`,
     `save_global_geometry`, the `console_expanded` side write, and
     `load_iced_settings` (65 call sites in 21 files under `S/`).
  4. Presentation: `LayoutStore::save_async` for Live becomes a shard patch
     on settle (mouse-up), through an outbox under the GPUI root
     (`presentation-outbox.json`, 64 KB cap, request-ID replay, `Aborted`
     drops the entry). Remove `remember_live_source`, the
     `live-activation.json` writer and the `DeviceViews` writer for Live.
  5. Stop taking the desktop `.task-host.lock` in
     `S/lifetime.rs::CheckedLifetime::hold_source` once D is active (the
     agent holds it).
  6. Preview keeps its isolated root, with an in-memory presentation.
  7. Guard test `tests/stage4_state_guard.rs` (no GPUI symbol for the
     writers listed in the slice 2 row), `presentation_no_write_on_resize`,
     `presentation_outbox`, `settled_selection_skips_catalog`,
     `old_writers_fenced` (GPUI half) and the idle budget with the Stage 4
     assertion.
  8. A per-path try-list for the user: first launch, "Moving settings"
     retry, settings edits, theme and fonts, resize, quit with the agent
     down, Preview.

**Slice 2C and review-fix record (same branch, 2026-12-14).**

- Review fixes, findings 1–3 and 5–8 (`b9bee985`): the agent's own fence is
  the Iced lease proof; P sends uncontained terminals and refused
  workspaces to `presentation-seed/recovery/` instead of sticking in
  `staged`; presentation Patch and Watch need P; staging clears stale
  directories; `host-settings.last-good.json` fallback and
  `state-activate --repair [--desktop-root PATH]`; a staged D with a raised
  floor finishes on resume; a missing catalog snapshot is fatal once any
  handoff is active; HostSettings Get and Watch need a device.
- 2C item 1, core half, and the launcher floor check (`23839b4c`):
  `gitterm_core::remote::stage4_client` (trust one installation ID, save the
  secret before `EnrollDevice`, retry with the same request, headers on
  every call) and `live_catalog_startup::floor_refusal` before Live mounts.
- Path text fixed: P's `recovery/` and `host-tab-imports/` are under
  `presentation-seed/` (review finding 12, second half).
- **Finding 4, the lock handover (design, not built).** The first proven
  handshake and `ActivateDesktopState` run in the Live connect step, before
  `LiveStartup::prepare` takes `.task-host.lock` (`hold_source`). Until
  then this GPUI has mounted nothing, so nothing of it writes. The agent
  takes the lock as its fence during D and keeps it. From then on a
  Stage 4 GPUI never calls `hold_source` (item 5): its only writes go
  through the agent. So there is no moment with two writers, and the only
  moment with none is while nothing is mounted. "Moving settings" runs in
  that same step. Item 5 cannot land before item 3: skipping `hold_source`
  while the desktop store still writes `settings.json` would leave an
  unfenced writer.
- Review findings 9–11 and the first half of 12 (`62fa2570`): sessions
  below a raised floor end; `ActivateDesktopState` checks the GPUI file
  digests; the fence registers before locking; saved terminals without a
  UID are matched by cwd and command; corrupt P records go to recovery.
  Core `stage4_settings` and `stage4_outbox`.
- 2C items 1–3, most of 4, and 5 (the commit after `62fa2570`), all
  gated on `stage4_live::enabled()`: the GPUI vault and connect step
  with "Moving settings"; the settings snapshot published to `host_view`;
  settings, chat picks, guidelines and the `console_expanded` write
  through the agent; `DesktopStore` in agent-held mode (no settings
  load, save or guidelines write); the outbox (debounced: one patch per
  shard once changes settle); workspace layouts as shards (I1, I2);
  `hold_source` and `remember_live_source` skipped; `launch_mode` reads
  the floor (I9, I13).
- **Decision I4–I6 (coordinator, 2026-12-14): option (a).** The catalog
  contract does not change (Stage 3 changes the catalog in a separate
  PR; the two are not coupled). Selection (the active workspace and each
  workspace's active tab), collapsed issue groups and collapsed repo
  groups are per device: the device's `global` shard owns them. The
  desktop store overlays them on the catalog document where it reaches
  the app (`DeviceViews::project`, at startup and on every catalog
  update), so every reader (`data.rs:894,1442` and the rest) sees the
  shard's values. An edit that changes only them sends nothing to the
  catalog (`keep_catalog_selection`). Edits and catalog actions that
  create, open, move or close a workspace still select in the catalog as
  before, and the store mirrors this device's choice into the shard in
  the same step. A field the shard does not have yet is seeded once from
  the catalog and written to the shard (a selection of `null` included),
  so the catalog's copy is never read again. Tests:
  `device_selection_and_folds_come_from_the_shard_not_the_catalog` (core)
  and `settled_selection_skips_catalog` (GPUI, real agent).
- **I7** is the same change: with Stage 4 `DeviceViews` keeps remote
  views and a remote selection in the shard's `remote_views` and
  `selected_workspace`, and has no file path (`remote_views_go_to_the_shard`).
- **Follow-up (accepted deviation, no code yet):** a chat pick in flight
  is not visible to a chat opened before the agent answers. The old
  desktop-store queue gave that ordering.
- **Preview in memory (try-list path 18).** With Stage 4 the GPUI root
  writer (`preview::Writer`) keeps every save in memory for the session:
  Preview's layouts, `local-workspaces.json`, its review marks and the
  rename aliases (`workspace-identities.json`, I8, also in Live). A layout
  saved this session is read back from memory. Review marks reload from
  disk when the review view reopens, so a Preview mark lasts while its
  view is open (accepted: Preview is the isolated sandbox).
- **F1, focus picks.** With Stage 4 the Work sidebar reads and saves the
  focus pick in the device's `global` shard, `overview_focus` by workspace
  UID (the shape handoff D imported); `overview-focus.json` is not used.
- **S14, profiles.** `workspace_settings::load_profiles` reads the
  agent's read-only `profiles` group through `host_view` once the agent
  holds the root; applying a profile is the same env edit as before.
  Deviation from §1.1 S14 ("an agent-side catalog patch by profile
  name"): that needs a catalog mutation, and the catalog contract does
  not change in this stage (decision I4–I6).
- **Park → presentation.** Done in the overlay rather than as an agent
  write to device shards: when the device's selected workspace is parked
  or closed by any client, `DeviceViews::project` selects its neighbour
  by the catalog's park rule (its old open ordinal, kept in range), so a
  park from the phone or MCP moves this device's selection as before.
  The device stays the only writer of its shards.
- **Idle budget.** `big_workspace_attention_pulse_budget` also asserts
  zero Stage 4 writes (staged presentation, outbox sends, settings sends)
  and zero GPUI root saves during the ten idle seconds.
- **Cutover (done).** `stage4::CLIENT_STORES = ["d", "p"]`. GPUI Live
  always connects to the agent (`LiveStartup::prepare`); its desktop
  store is always built on the device shard. Deleted, not gated: the
  `live-source.json` writer (`remember_live_source`), the app's desktop
  `.task-host.lock` (`hold_source`), the `overview-focus.json` queue
  (`queue_focus`, `flush_focus`, `save_focus`), the desktop-store
  fallbacks of `save_settings` and `save_chat_pick`, the guidelines
  write without the agent (now `AGENT_DOWN_EDIT`), and the GPUI root
  writer's disk queue (`preview::Writer` keeps saves in memory; a guarded
  store reads this session's saves back through `Writer::read`).
- **Guard.** `tests/stage4_state_guard.rs` scans the production code of
  every GPUI crate and `gpui/src` (comments blanked; test files and inline
  `#[cfg(test)]` modules, functions and impls skipped) for the deleted
  writers by symbol, in method and UFCS form, plus `DesktopStore::open(`
  and `with_lock(`. It also fails on any function that holds a write call
  (`fs::write`, `write_atomically`, `File::create`) next to `settings.json`,
  `layout-` or `overview-focus.json`, except `remember_first_live_source`.
  It checks that the one Live desktop store call passes the device shard
  as an argument, and that the build names `d` and `p` (review fix 5).
  Bare file names are not forbidden, because Preview keeps read-only
  readers of the historical files (`load_iced_settings_from`, `load_focus`,
  the launch-mode reads).
- **`old_writers_fenced`, GPUI half.** `agent_down_connect_writes_nothing`
  (connect with no agent waits, writes nothing to the desktop, GPUI or
  agent root, and leaves the desktop lock free) and
  `live_lifetime_never_takes_the_desktop_lock`.
- **Residual.** `remember_first_live_source` still writes
  `live-source.json` before handoff D is active (the pre-D handover, so
  the restart after activation lands in Live); it is a no-op once the
  floor names D. Core `DesktopStore` keeps its file-mode settings writer
  and the `DeviceViews` file backing for Iced, tests and fixtures
  (`with_workspace_catalog(None)`); core `WriterLease::replace_layout`
  keeps its disk path with no app caller. Live review marks stay on
  `review-viewed.json` until handoff V.
  The per-path try-list is `AGENT-ONLY-stage-4-slice2c-trylist.md`.

**Slice 3 record (2026-12-16).**

- Parent `65b6bcc174d1588c9047dfedf93c3b9a5cd3ba90`. Sections 2.2 and 5
  conflict on this parent. The slice-2 connect writer holds the GPUI
  lifetime lease and writes to the separate desktop root. The desktop
  root fence can already be held by the agent. The connect save queue
  closes on app shutdown, so ending the local-owner connection leaves
  both queued saves and new submissions able to write.
- Parent fixture `n_cannot_fence_the_parent_connect_writer_by_ending_its_session`
  used the parent `LiveConnectRoot` writer and `Stage4Floor` in an isolated
  checkout. With the desktop root fenced, the fixture raised N, waited
  for the old session's termination signal and verified that the floor
  refused a new `d,p` handshake. The queued save and a new submission
  both succeeded, changing `remote-agents.json` and adding token files.
  The niced fixture run exited 101, with 0 passed and 1 failed.
- The coordinator resolved the fence in §2.2 on 12-16.
- `relay_bench` on arm64 Mac17,7, 2026-12-16. 70 streams and 256 MiB of
  fixture PTY output. The niced run exited 0.

  | Measurement | Direct | Relay | Difference |
  |---|---:|---:|---:|
  | PTY throughput | 113.2 MiB/s | 108.6 MiB/s | 96.0% of direct |
  | Terminal output p95 | 0.134 ms | 0.338 ms | +0.204 ms |
  | Chat event p95 | 0.071 ms | 0.140 ms | +0.069 ms |
  | Quiet stream p95 with hot PTY | 0.087 ms | 0.240 ms | +0.153 ms |

- The sustained relay fixture delivered ordered catalog and terminal frames
  for 60.22 s. The restart fixture kept the remote PTY alive and received
  its replay on the new local listener.
- The retained probe ran again against `65b6bcc1` and exited 101. Ending the
  old transport left both old saves able to change the source. The niced
  scratch runs below also exited 101 with the slice behavior reverted.

  | Reverted behavior | Failed regressions |
  |---|---|
  | N drain and activation unavailable | `n_waits_for_old_sessions`, `old_writers_fenced_n`, `n_excludes_new_old_sessions_until_source_ownership_switches`, `import_n_precedence`, `credential_copied_not_moved`, `tokens_not_in_backups`, `env_ref_needs_re_entry` |
  | Relay and connection test RPC unavailable | `relay_owner_only`, `relay_strips_credentials`, `list_is_redacted`, `relay_stream_cap`, `relay_cap_slot_freed`, `relay_streams`, `relay_reattach_after_agent_restart`, `relay_bench`, `missing_endpoint`, `gpui_never_reads_token` |
  | Keychain deadline bypassed | `keychain_never_hangs` |
  | Handler reads an unregistered header | `relay_allowlist_derived` |
  | GPUI projection carries a legacy token ref | `gpui_never_reads_token` in the GPUI workspace |

- The default and Excalidraw root workspace tests, focused Stage 4 tests
  and guard, root build, and the GPUI workspace tests exited 0. GPUI's shell suite
  passed 1,396 tests, including the 71-pane idle redraw budget and the
  parked terminal fixture. Formatting and Clippy with `-D warnings`
  passed in both workspaces.
- Relay work is constant per frame and independent of catalog size or chat
  history. A new stream does one device check and one connection lookup.
  The 70-stream fixture exercises a shared upstream channel. Connection
  snapshot changes update the machine menu and open picker when the rows
  they display change.
- Coordinator live checks remain the laptop-to-mini relay benchmark and
  stream reattach across a local-agent restart.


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
| S10 | `C/remote/phone/agent_host.rs:370-379` (`host_chat_defaults`, called at :280 and :680) | R (agent) | phone chat defaults read from the desktop root, including the host's `chat.last` | Snapshot (PHONE-DEFAULTS-HOST). Group `chat` keeps `last` (§2.1, `chat.last`) |
| S11 | `C/task_host/create.rs:17-34`, `C/task_host/exec/runs.rs:630-643` | R (agent) | `task_worktree_root`; whole settings read per call | Snapshot |
| S12 | `src/agentd/server.rs:561-573` → `C/guidelines.rs:104,237` | R (agent) | `agent-guidelines.json` read from the desktop root on each Claude start | Host settings group `guidelines` |
| S13 | `C/desktop_store.rs:680-745`, `S/workspace_settings_sheet.rs:97` | R/W | guidelines enable and per-repo off, read-modify-write of agent-guidelines.json | `PatchHostSettings{guidelines}` (owner) |
| S14 | `C/workspace_settings.rs:61-68`, `C/desktop_store.rs:752`, `S/workspace_settings_sheet.rs:115,164` | R | `profiles.json`. Nothing writes it except the V5 import | Imported once into a read-only host settings group `profiles` (decided, §7.5). Applying a profile becomes an agent-side catalog patch by profile name |
| S15 | `src/config.rs:1586-1694`, `src/main.rs:10026-10040` and its edit sites, `:9306-9326` | R/W (Iced) | whole-file saves; instance carry-over on first launch | Historical, behind the fence. Carry-over logic is reused once by the import (§2.1) |
| S16 | `src/config_import.rs:102,177` | W (Iced) | V5 first-launch import copies `profiles.json`. settings.json is not among its items | Historical. Import consumes its result |
| S17 | `S/chat/controls.rs:12-24,225-240` (`new_chat_selection`, `remember_model`/`remember_effort` through `edit_settings`); callers `S/chat.rs:643,2725`, `S/sessions.rs:1993`; core `C/settings.rs:427-448`, `C/chats.rs:425,455` (`resolve_claude_launch`, `new_claude_chat_config`) — pinned to `4983e0e0` | R/W | the host-level last model and effort pick: GPUI writes it on each pick, and every new local Claude chat starts from it when `remember_last` is on (default true, `C/settings.rs:409,430`) | Host settings group `chat`, field `last`, written through `RememberChatPick` (§3.1). Agent-side starts and GPUI starts read the snapshot. See §2.1 |
| S18 | `S/remote_shell.rs:1666-1668` (`new_claude_chat_config(&self.chat_defaults)`), `S/workspace_settings_sheet.rs` for remote workspaces — pinned to `4983e0e0` | R | a chat started in a remote workspace takes its model and effort from the laptop's settings; the remote-workspace settings sheet shows and sends the laptop's values | Kept as v6 (decided): the client sends the laptop's values, now read from the laptop's `HostSettings` snapshot |

### 1.2 Session inventory and presentation

| ID | Where | R/W/job | Today | Stage 4 destination |
|---|---|---|---|---|
| I1 | `S/layout.rs:36-49,223-319,323-355`; `S/lib.rs:2558-2640,2811-2900` | R/W | `layout-<key>.json`: the dock tree, `regions`, and `terminal_sessions` written through the preview Writer thread | Dock tree and regions become a presentation shard per workspace (local catalog UID, or the device-view key for remote workspaces). `terminal_sessions` is reconciled at handoff P (§2.1). The GPUI layout writer is deleted for Live |
| I2 | `S/lib.rs:2673-2729` (`subscribe_dock`), `:3893-3910` (`update_regions`), `:4081-4092` (`finish_resize`), `:2433`, `:4843`; `S/sessions.rs:350-367`; `S/work_sidebar.rs:3910,3978,4029`; `S/agent_sidebar.rs:355`; `S/park.rs:490-496`; `S/git_view.rs:1662-1666`; `S/find_sidebar.rs:3691`; `S/task_panel.rs:3359,3582` | W | `save_layout` on each dock event, mouse-up, region change, tab close, park and task adoption | `PatchPresentation`, coalesced per shard at the settled boundary. Inventory facts (task IDs, session UID) are already catalog tab metadata (Stage 3); delete the layout copies |
| I3 | `S/lib.rs:453-461` | R | bottom geometry seeded from settings when no layout exists | Seed transform |
| I4 | `S/lib.rs:1800-1835` | W | `persist_live_selection` sends catalog `SelectWorkspace` for the active workspace and tab | Presentation global shard |
| I5 | `S/work_sidebar.rs:2124-2160`; `src/agentd/workspace_catalog/selection.rs:9-95` | W | `collapsed_issue_groups` stored in the shared catalog row | Presentation, keyed by workspace UID |
| I6 | `S/workspace_bar.rs:1664-1672`; `src/agentd/workspace_catalog/desktop_edits.rs:208-218` | W | `collapsed_repo_groups` stored in the shared catalog | Presentation, keyed by connection identity |
| I7 | `C/desktop_store/device_views.rs:20,23-27,29-39,183-188,385-401,404-440` | W | `remote-workspace-views.json` (remote view open state and selection) written on every catalog commit. Its key is `{host: <connection id>, workspace_uid: <agent_workspace_uid>}` | Presentation, keyed by the same device-view key (HOST-OWNS-WORKSPACES) |
| I8 | `S/workspace_config.rs:53,64-74,158-215` | R/W | `workspace-identities.json` rename aliases and `local-workspaces.json` (Preview) | Aliases are consumed by the seed match and then retired. Preview uses its isolated service |
| I9 | `S/live.rs:27-44` | W | `live-source.json` | Handoff P verifies it against `activation.source`. Deleted when Stage 4 activates (the handshake carries the source) |
| I10 | `S/lib.rs:1837-2030`; `S/remote_shell.rs:178-190,542,1368-1420`; `S/owner.rs:814,870,1014`; `S/remote_workspaces.rs:147,1893,2208` | W | tab and bottom-terminal edits through the Stage 3 catalog | Already agent-owned (Stage 3). Remove the `console_expanded` settings side write (S5) |
| I11 | `S/lifetime.rs:18-56,133-142`; `S/lib.rs:6379-6401,490-517` | job | quit barrier drains the desktop store (settings) and the preview writer (layout) | The barrier keeps only the presentation outbox flush (§5, Agent down) |
| I12 | `src/main.rs:10079-10101,10258,32535-32611` | W (Iced) | `workspaces.json` | Historical (Stage 3 fence) |
| I13 | `S/live.rs:27-31` (`prefs_path`), written by Live activation (`S/live.rs:345`), read by `launch_mode` (`S/live.rs:114`); read by the Stage 3 import as the legacy Live record (`src/agentd/workspace_catalog/import.rs:47,356-372`) — pinned to `4983e0e0` | R/W | `live-activation.json` in the GPUI root: `{root, app_version, backup}` from the GPUI-side Live activation. It tells the launcher to start Live, and tells the Stage 3 import where the Live backup is | Historical once Stage 4 activates. Handoff P fingerprints it in its receipt and checks `root` against `activation.source`. It is never imported. The Stage 4 GPUI stops writing it, and `launch_mode` selects Live from the agent's active receipts instead. The Stage 3 import reads it only during catalog activation, which completes before Stage 4 can run, so that read is unchanged and never sees a Stage 4 write |

### 1.3 Connections

| ID | Where | R/W/job | Today | Stage 4 destination |
|---|---|---|---|---|
| C1 | `C/remote/config.rs:6-26,43-77` | schema/merge | `remote-agents.json` first; embedded `remote_agents` follows, first ID wins | Agent `connections.json`, same precedence at import |
| C2 | `C/remote/connect.rs:64-202`; `S/connect_form.rs:50-105,211-273` | W | connect form upsert; raw tokens go to `tokens/<id>.token` (0600); `env:`/`file:`/`keychain:` refs kept as typed | `UpsertConnection` (local owner). The agent stores the credential |
| C3 | `C/remote/token.rs:10-107` (the `security` subprocess at `:72-82`, no timeout); `C/remote/client.rs:372-418` and per-RPC sites | R | the client resolves the token ref and sends the bearer on every RPC | Only the agent resolves, with a bounded, non-interactive Keychain read (§3.3). Clients use the connection relay |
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

There is no pinned host identity today. `RemoteAgentConfig`
(`C/remote/config.rs:5-20`, `4983e0e0`) holds only `id`, `name`, `endpoint`,
`auth` and the command fields, and the bearer goes to whatever answers at the
endpoint. Stage 4 keeps that (decided): the relay sends the bearer to the
configured endpoint as v6 does. Host pinning is future work, to go with TLS on
the remote listener (§7, skipped).

### 1.4 Work notes, issue titles, focus and review marks

| ID | Where | R/W/job | Today | Stage 4 destination |
|---|---|---|---|---|
| W1 | `S/work_background.rs:31-65`, `S/lib.rs:6521` | setup | notes root `~/Work`, disabled for an isolated config dir; `NotesWriter::authorize` | Agent `WorkJobs` with the same root and the same isolation rule mapped to the agent root (§6) |
| W2 | `S/work_background.rs:86-161` | job | 5 s loop running `next_job` serially | Agent scheduler that sleeps until the next due job |
| W3 | `C/work_notes.rs:24-32,151-179,494-806` | R/W (git) | probe; status every 60 s; commit after 10 min quiet; push with one rebase retry; ff-only sync every 15 min | Same code, run by the agent |
| W4 | `S/work_background.rs:169-184`, `S/park.rs:480` | trigger | park requests a commit | The agent's park transition (Stage 3 owns park) calls `request_commit` in-process |
| W5 | `S/work_background.rs:112-126` | shutdown | waits for an in-flight commit or push, flushes focus, saves the issue cache | Agent shutdown drain |
| W6 | `src/main.rs:2433-2452,16426-16451,15003-15006,24061,24961-24965`; `src/work_notes.rs` | job (Iced) | the same notes loop | Historical, fenced |
| T1 | `C/issues.rs:1-34,310-332,400-470,497-524,541-700` | schema/R/W/job | `issue-titles.json` (about 160 KB for 431 issues; one prefix alone is about 100 KB); `linear` CLI rounds of at most 20 keys; fresh for 1 h, not-found retried after 24 h; whole-file atomic save | Agent `IssueTitles` store, one file (`issue-titles.json` in the agent root); same fetch code |
| T2 | `S/lib.rs:925-940`, `S/work_background.rs:206-342,411-435` | job | 5 s tick; keys from the active workspace's Work pane when shown; `try_lock` dedupe; 10 min failure backoff in memory | Interest-driven agent job: the union of subscribers' shown keys, one round host-wide |
| T3 | `S/data.rs:1419-1421`, `S/work_background.rs:245-257` | R | each sidebar load re-reads the cache | `WatchWork` snapshot and issue deltas |
| T4 | `src/work_issues.rs:19-200`, `src/main.rs:24961` | job (Iced) | the same poller | Historical |
| F1 | `S/work_background.rs:185-205,356-408`, `S/work_sidebar.rs:815-819,1053-1072` | R/W | `overview-focus.json` read-modify-write, keyed by folder | Presentation (device), keyed by workspace UID where uniquely matched |
| F2 | `src/workspace_overview.rs:64-72,133`, `src/main.rs:21482,30995-31012` | R/W (Iced) | focus picks | Historical |
| R1 | `C/review/viewed.rs:9-104`; `C/review/collect.rs:604-622,675-681` | schema/R/W | `review-viewed.json`, keyed checkout path → file → content ID, read-modify-write with no lock | Agent `ReviewMarks`, keyed by host, checkout identity, file and content ID |
| R2 | `S/content/session.rs:562-575,1120-1135`; `gpui/crates/review/src/view/aggregate.rs:114-117,181-183,232-268`; `gpui/crates/review/src/marks.rs:16,25` | R/W | toggle → `save_changes` runs synchronously on the UI thread (Live); Preview uses its own file | `PatchReviewMarks` off the UI thread; load from `GetReviewMarks` |
| R3 | `src/main.rs:17585-17597,17644-17647` | W (Iced) | synchronous save | Historical |

### 1.5 Assigned to other stages

- `github-accounts.json` (desktop root). Read by GPUI `S/pr_live.rs:1071-1079`
  (`read_accounts`, `4983e0e0`), watched by `C/find_watch.rs:160` and named in
  `C/work/pr_actions.rs:142`. It is PR-identity state, so it goes to **Stage 6**
  with the other PR consumers. Stage 4 neither imports nor fences it. The
  Stage 4 guard does not list it, and the slice 6 trace allowlists its reads.

Measure done against the IDs: every non-Iced row is deleted from the client or
re-pointed to the listed service, with its slice's test. Every Iced row is
covered by the fence test.

## 2. One-time import

There are five independent handoffs, one per source group. Each has its own
receipt (Store handoff: "one move per store").

| Handoff | Sources | Destination (agent root) |
|---|---|---|
| **D: desktop settings** | Desktop root: `settings.json`, `profiles.json`, `agent-guidelines.json`, `overview-focus.json`; newest `instance-*/config.json` (only when settings.json is missing) | `host-settings.json`; `presentation-parts/desktop.json` (the presentation keys of settings.json and the resolved focus picks; not claimable) |
| **P: presentation seed** | `presentation-parts/desktop.json` from D. GPUI root: `layout-*.json`, `workspace-identities.json`, `remote-workspace-views.json`; `live-source.json` and `live-activation.json` (verified, not imported). Agent catalog: the frozen selection fields `active_workspace`, `active_tab`, `collapsed_issue_groups`, `collapsed_repo_groups` | `presentation-seed/` (claimable); catalog tab additions for orphan local layout terminals; `presentation-seed/host-tab-imports/` for orphan terminals of remote workspaces |
| **N: connections** | Desktop root `remote-agents.json`, `remotes.json`, `tokens/*.token`; catalog document top-level `remote_agents`, `remote_sessions` and `workspaces[].remote_session` (already in the agent) | `connections.json`, `connection-credentials/` (0700 directory, 0600 files) |
| **K: Work cache** | Desktop root `issue-titles.json` | `issue-titles.json` (one file) |
| **V: review marks** | Desktop root `review-viewed.json` (never the Preview copy) | `review-marks/<checkout-key>.json` |

D can activate on a headless host. P stays `pending` until a GPUI root is
supplied (§2.4). Only two things count as supplied:

- the default GPUI root (`~/.config/gitterm-gpui`, with no
  `$GITTERM_GPUI_CONFIG_DIR` override), sent by a GPUI's
  `ActivateDesktopState`, even when it holds no P source file (coordinator
  decision, 2026-12-14, review fix 2: on a fresh install or a new Mac, P is
  seeded from the settings' presentation keys and the catalog selection,
  and layouts start at defaults; no `state-activate` step is needed);
- an explicit `state-activate --gpui-root PATH` that lists the files it found
  and asks for confirmation (or `--yes` in a script).

A non-default root sent by a GPUI (Preview, a test or an override) does not
count without that confirmation: P stays `pending`, and that device runs on
defaults and claims nothing. A Live GPUI offers its root whenever P is not
active and leaves the decision to the agent; neither side counts files.

### 2.1 Fields and unknown data

- **Imports work on the raw JSON tree, not on the typed structs.**
  `RemoteAgentConfig`, `CachedIssue`, the viewed marks and the layout structs
  have no `#[serde(flatten)]` extras. Each destination record keeps a
  per-object `extra` map, in the same object, for keys the import does not
  classify. Unknown keys are never projected to snapshots (device identity
  design).
- **settings.json split (handoff D).** Use the field table in the device
  identity design, §"Inventory of the three mixed sources":
  - Presentation keys go to `presentation-parts/desktop.json`: fonts including
    the legacy scalar, `theme`, `chat_width`, `sidebar_width`, `show_hidden`,
    `console_height` and `console_expanded`.
  - Everything else goes to `host-settings.json` grouped by top-level key. That
    covers `chat` **including `last`** (see `chat.last` below), `editor`,
    `agent_presets`, `quick_commands`, `task_worktree_root` (keeping the
    omitted root-relative default), `max_concurrent_local_tasks`, `review`,
    `policy`, `usage`, `notifications`, `pr_watch`, `delegations`,
    `work_notes`, `stt_enabled` (keeping field presence), `stt_model_path`,
    `scrollback_lines` and `terminal_log_mirroring_enabled`.
  - Unknown top-level keys and nested unknowns go to `extra` on their group.
  - Keep the exact source bytes as `stage4-sources/<sha256>.json` (0600).
  - If settings.json is missing, apply Iced's carry-over (`CARRY_OVER_KEYS`,
    `src/config.rs:1564,1627-1694`) from the newest instance config, else
    defaults. Record which path was taken in the receipt.
  - A malformed settings.json blocks handoff D with the parse location.
    Matching today's "refused, never overwritten" rule
    (`C/desktop_store.rs:988-1036`), it is never defaulted.
- **`chat.last` keeps v6 behaviour (decided).** The host-level last pick stays
  in host settings group `chat`. With `remember_last` on (the default), every
  new Claude chat started on this host starts from it, whoever starts it.
  Callers, traced at `4983e0e0`:
  - writers: GPUI `S/chat/controls.rs:238-239` (`remember_model`,
    `remember_effort` through `edit_settings`) becomes `RememberChatPick`. The
    agent applies `ChatDefaults::remember_*` (`C/settings.rs:437-448`) to the
    current group, so a pick never races a defaults edit. Iced writers
    (`src/main.rs:26257-26259,27338-27342`) are historical;
  - agent-side readers: phone starts `C/remote/phone/agent_host.rs:280,680`
    through `host_chat_defaults` (:370), and `C/remote/phone/settings.rs:195,220`.
    They read the snapshot;
  - GPUI readers: `S/chat/controls.rs:12-24` (`new_chat_selection`, used by
    `S/chat.rs:643,2725`) and `S/sessions.rs:1993` read the `HostSettings`
    snapshot instead of `load_iced_settings_from`;
  - the core resolver is unchanged: `C/chats.rs:425` (`resolve_claude_launch`)
    and `:455` (`new_claude_chat_config`) take a `ChatDefaults` value;
  - remote-workspace chats keep the laptop's values (S18).

  Device presentation may hold a per-device copy of the last pick for display
  only. No start path reads it.
- **Guidelines and profiles.** `agent-guidelines.json` (`enabled`, `off_repos`)
  becomes group `guidelines`. `profiles.json` becomes read-only group
  `profiles`, preserving names and env maps exactly (decided, §7.5).
- **Focus (handoff D).** `overview-focus.json` folder keys are resolved by a
  unique checkout match against the catalog and go to the desktop part. The
  rest go to recovery.
- **Layout (handoff P).**
  - Validate `version`.
  - Map each `layout-<key>.json` to a workspace in this order: the old key,
    then the rename aliases (`workspace-identities.json`), then a unique match.
    A local workspace matches against the local catalog (device identity
    §"One handoff" step 3). A remote workspace matches on the device-view key
    `{host: <connection id>, workspace_uid: <agent_workspace_uid>}`
    (`C/desktop_store/device_views.rs:23-27,385-401`), never against the local
    catalog alone.
  - The dock tree, sizes and `regions` go to the seed's shard for that key:
    `ws-<uid>.json` for a local workspace, `remote-<host>-<uid>.json` for a
    remote one.
  - `terminal_sessions` entries are reconciled:
    - an entry whose `session_uid` is already a catalog tab is dropped, as
      `S/lib.rs:2874-2882` does today;
    - for a **local** workspace, other entries become catalog tab descriptors
      through the Stage 3 writer as one ordered `EditDesktopTabs` intent with
      the handoff ID. That covers `cwd`, `startup_command`, `task_id`,
      `task_session_id`, `session_uid` and `chat_session_id`, and the bottom
      flag comes from dock membership;
    - for a **remote** workspace, entries never become local catalog tabs
      (HOST-OWNS-TABS). They are written as a host-side tab import file,
      `presentation-seed/host-tab-imports/<host>/<workspace_uid>.json`, in the
      Stage 3 `catalog-import-legacy` format (`import_id`, `tabs`,
      `bottom_terminals`). The owner runs
      `gitterm-v6-agent catalog-import-legacy WORKSPACE_UID FILE` on that host,
      where the Stage 3 owner-only import checks containment. The relay cannot
      do this, because the remote sees the shared bearer, not its owner.
      Entries that cannot be expressed in that format go to recovery;
    - the numeric `id` is only a join key for pane references.
  - Nothing launches.
  - Unmatched or ambiguous files are kept whole in `presentation-seed/recovery/`.
- **Selection and views (handoff P).**
  - The catalog selection fields become seed globals by UID, using the imported
    order.
  - `remote-workspace-views.json` rows become seed entries keyed by the
    device-view key.
  - **The catalog selection fields are frozen (decided, §7.6).** After D
    activates, no Stage 3 client can connect (the floor, §2.2), so nothing
    writes them. Stage 4 clients neither read nor write them. P reads them
    once as a seed source, possibly long after D on a headless host. They are
    removed in the Stage 6 store cleanup, which owns catalog schema changes.
- **Connections (handoff N).**
  - Use remote-agents.json first, then embedded rows, first ID winning
    (`C/remote/config.rs:64-77`).
  - Keep `id`, `name`, `endpoint`, `shell_command`, `session_commands`,
    `remote_sessions` and `remote_session` exactly, including the
    `identity_file` path.
  - Credentials (decided, §7.1 and §7.2):
    - `file:` refs under the desktop `tokens/` directory are copied into
      `connection-credentials/<id>` and the ref is rewritten to the agent copy.
      The source is left untouched.
    - `file:` refs elsewhere and `keychain:` refs stay refs. The agent
      resolves them (§3.3).
    - `env:` refs are imported as rows with `credential: needs_re_entry`. The
      launchd agent has no GUI environment, and none exist today.
    - Token bytes go only to `connection-credentials/`. `tokens/*.token` is
      never byte-copied into `stage4-sources/`, never stored in `extra`, and
      never fingerprinted by content in a receipt (the receipt records the
      path, size and mtime only).
- **Issue cache (handoff K).** One file. Prefix shards would be lopsided (one
  prefix is about 100 KB of the 160 KB). Keep every `CachedIssue` field and
  `prefixes`. Failures were never persisted, so there is no error metadata to
  import (`C/issues.rs:310-332`).
- **Review marks (handoff V).** Resolve each checkout path key to a canonical
  path and the admitted catalog checkout on this host. Marks for unmatched
  paths, including remote-host paths on a laptop, go to
  `review-marks/recovery.json` only (decided, §7.4). They are not pushed to
  the owning host.

### 2.2 Backup, atomicity and the fence against old writers

- **Writer lock.** Every handoff runs on the agent's Stage 4 writer under
  `StateLock::acquire_named_in_existing_root(agent, ".stage4-state.lock")`.
  It runs on a blocking thread and holds no catalog or registry lock while
  waiting.
- **Desktop root fence.** Acquire the source `.task-host.lock` before the final
  read. Hold it through activation, and keep holding it while the agent
  serves the activated stores (device identity §"Activation fence"). If the
  1(b) task host already holds that lock in the agent process, share its
  handle. Never open the lock file a second time in the same process. Iced
  fails with its existing busy-lock error.
- **Every handoff raises the local client floor.** The lock fences Iced only.
  A GPUI built before a handoff's slice would otherwise keep that store's
  writer: the connect form and token writer before N, the notes writer and
  issue poller before K (two git writers on `~/Work`), the marks writer
  before V. Edits would be lost silently. So:
  - A Stage 4 GPUI sends `gitterm-stage4-stores: <list>` on its local-owner
    handshake, naming each handoff it has cut over to (`d,p,n,k,v` once all
    slices ship).
  - The agent refuses a local-owner handshake that does not name every active
    handoff, with the "Update app" diagnostic (device identity, "Old client
    after activation"). A Stage 3 GPUI names none, so it is refused once D is
    active.
  - When a handoff activates, the agent first ends every open local session
    that does not name it (as revocation ends streams), then activates.
  - The agent writes `stage4-floor.json` (the list of active handoffs) in its
    root. With the agent down, a Stage 4 GPUI's launcher reads it read-only
    and shows "Update app" for any active handoff it does not name, including
    names it does not know. A missing file means no active handoff. A file
    that exists but cannot be read or parsed shows "Agent unavailable", never
    "Update app", and mounts nothing. Slice 2 ships this check generically, so
    every later build inherits it.
  - **Handoffs with an external side effect wait for old sessions.** For K
    (the notes writer pushes `~/Work`) and any later handoff whose old writer
    acts outside the host's files, ending a session does not stop work it
    already started: an in-flight `git push` from an old client keeps running.
    So activation of K first waits, up to 30 s, until no local client session
    below the new floor is still connected. If one remains, activation is
    refused with "An older GitTerm is still connected; quit it and retry", and
    the receipt stays `staged`. D and P end old sessions and proceed.
  - **N waits for older connection writers (coordinator 12-16).** A slice-2
    Live GPUI can finish queued connection saves and submit more while its
    lifetime lease is held, including under an overridden GPUI root. N
    pauses admission of older clients and waits up to 30 s for existing
    sessions that lack `n` and any possible older writers still holding
    their desktop or GPUI lease. If one remains, return "Quit the older
    GitTerm, then retry" and leave N inactive. Headless `state-activate`
    applies the same check. The final source read follows the drain and
    runs while older clients are fenced. Once N activates, the historical
    connection and token files stay unchanged (§5).
  - **V waits for older review marks writers.** The historical GPUI writes
    review marks synchronously from the pane even after losing its agent
    session. V closes admission to clients below its floor and checks both
    admitted sessions and GPUI lifetime leases, including overridden roots.
    A writer still present after 30 s leaves the receipt staged and the
    source unread. Activation imports only after the drain.
  - A GPUI mounts Live, and with it every desktop writer (notes, issue poller,
    connect form, marks, layout), only after an accepted handshake. Slice 2
    also verifies that a Stage 3 GPUI with the agent down starts no
    desktop-root writer. If it does, slice 2 stops and reports the gap.
  - Each activating slice has an `old_writers_fenced` test (§5).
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
  for every imported file except token files, with size, mtime and SHA-256 in
  the receipt. Sources stay in place as historical data. The Stage 3 Live
  backup is not reused: settings.json and layouts have changed since then.
  Byte copies replace a second full-tree copy.
- **Atomic activation per handoff.**
  1. Write all destination files into `stage4-staging/<handoff>-<id>/`, then
     fsync.
  2. Write the receipt as `{handoff, id, source identity (dev, inode), file
     fingerprints, state: "staged"}`.
  3. For P, apply the local catalog tab additions as one Stage 3 intent keyed
     by the handoff ID. The receipt records the catalog receipt.
  4. End sessions below the new floor, then rename the staging directory into
     place (one directory rename on the same volume), sync the parent, add
     the handoff to `stage4-floor.json`, and replace the receipt with
     `"active"`.

  Readers use a store only when its receipt is `active`. A crash before
  step 4 leaves the store inactive, and a retry resumes from the receipt.
  Source and destination roots must be separate, with no symlink or alias
  (`state_lock::separate_agent_root`, as Stage 3 does).
- **Seed claim** follows device identity step 4, and needs P `active`. The
  first verified Live local GPUI device on this installation claims
  `presentation-seed/` on its first `GetPresentation`. The claim marker,
  device shards and receipt commit together, and a concurrent claimant gets
  defaults.

### 2.3 Second run

- An `active` receipt for the same canonical source returns that receipt
  without reading the historical files (Stage 3 pattern).
- A different source is refused, and so is a receipt in an unknown state.
- A `staged` receipt resumes. A `pending` P receipt waits for a GPUI root.
- Changes to historical files after activation never re-import. The agent
  reports divergence once per start, as Stage 3 does for the catalog source
  (`src/agentd/workspace_catalog/import.rs:240-252`). There is no `--replace`
  mode; this plan does not add one.
- A consumed seed stays consumed through revocation, reinstall and rebind.

### 2.4 Reuse of Stage 3 activation and device identity

- The source root comes only from the active catalog receipt
  (`workspace_catalog::Activation.source`). Stage 4 refuses to run before
  catalog activation, so the root and its identity are already verified.
  `live-source.json` and `live-activation.json` are checked against it, never
  trusted.
- Reuse these Stage 3 helpers:
  - `iced_retirement` source checks;
  - `verify_source_identity`;
  - the `read_legacy_document`-style fingerprinting;
  - the `disk::persist`/`sync_root` atomics;
  - the source-copy convention.

  Move the generic ones from `src/agentd/workspace_catalog/{import,disk}.rs`
  into `src/agentd/state_handoff.rs`.
- **Triggers.**
  - The new GPUI's first local-owner handshake triggers D, P, N, K and V in
    that order, each only if that build names it. GPUI shows "Moving settings"
    with retry, as Stage 3 shows "Moving workspaces".
  - Headless hosts run `gitterm-v6-agent state-activate [--gpui-root PATH]`.
    Without `--gpui-root`, D, N, K and V activate and P stays `pending`. A GPUI
    launched there later supplies its root through `ActivateDesktopState`, and
    P then imports that root's `layout-*.json` and the other P sources, if
    that root counts as supplied (§2). A later confirmed
    `state-activate --gpui-root PATH` does the same.
  - Device identity supplies the local-owner TLS channel, the installation
    binding check and the seed-claim rules. Stage 4 adds no admission code.

## 3. Wire contract

All changes are additive. There are new services and messages in
`proto/gitterm/agent/v6/agent.proto`, and no existing field, number or RPC
changes. An old client never calls the new RPCs. Old phones and old remote
Macs (shared bearer) keep every RPC they use today. An old local GPUI gets the
upgrade diagnostic once a handoff it does not name is active (§2.2).

### 3.1 Services and capabilities

Each capability is advertised in `HandshakeResponse.capabilities` only while
its store is active. Clients send `gitterm-stage4: v1`, following the catalog
`REQUEST_CAPABILITY` pattern, plus `gitterm-stage4-stores` (§2.2).

| Service (capability) | RPCs |
|---|---|
| `HostSettings` (`host_settings_v1`) | `Get` → `{revision, groups: map<name, {revision, json}>}`; `Patch{request_id, [{group, expected_revision, json}]}` → receipt; `RememberChatPick{request_id, model or effort}` → receipt (applies `ChatDefaults::remember_*` to the current `chat` group, no expected revision); `Watch{from_revision, groups[]}` → snapshot, then ordered group deltas or `reset` |
| `DevicePresentation` (`device_presentation_v1`, from the device identity design) | `Get` (self only; performs the seed claim); `Patch{request_id, shard, expected_revision, fields}`; `Watch` (self) |
| `Connections` (`connections_v1`) | `List` → redacted rows; `Upsert{request_id, row, credential?}`; `Test{id}`, where the agent runs the handshake and returns a redacted result; `Watch` → row deltas |
| Connection relay (`connection_relay_v1`) | Not a new RPC set. A local-owner call to the agent carrying `gitterm-connection: <id>` is forwarded to that connection's endpoint under the rules in §3.3 |
| `Work` (`work_v1`) | `Watch{interest_keys[]}` → snapshot of notes status and the interesting issues, then deltas; `SetInterest{stream_id, keys[]}` (debounced and capped, §4) |
| `ReviewMarks` (`review_marks_v1`) | `Get{checkout}`; `Patch{request_id, checkout, [{file, previous_id, next_id or clear}]}`; `Watch{checkout}` |
| Activation (`stage4_activation_v1`) | `ActivateDesktopState{gpui_root, files[]}` (runs D, P and N in slice 3); `ActivateStore{handoff}` → receipt |

Rules that apply to every service:

- Every mutation carries a principal-scoped `request_id`. A retry with the
  same ID returns the original receipt, including after reconnect.
- `expected_revision` mismatches return `Aborted` with the current group or
  shard so the client can reconcile.
- Streams follow the Store handoff rule: a scoped snapshot, ordered deltas
  with a cursor, and an explicit reset on a gap. Queues are bounded at 256
  events per stream, and only replaceable state (settings group, shard,
  issue row) coalesces. Durable receipts keep their identity.
- Device-scoped streams also end when the device is revoked or rotated. They
  select on `DesktopIdentity::watch` (part 1, `f3cb0922`).

### 3.2 Authorization per principal

Device identity part 1 does **not** offer a "device without owner proof"
principal. Every connection on its proven listener has passed the mutual
owner-token proof at the transport (`local_host::owner_proof`, `f3cb0922`). A
device proof (`x-gitterm-device`, checked by `DesktopIdentity::authenticate`)
is an extra layer on that same connection. The `DesktopIdentity` service is
served only there. So the local principals are "owner proof with a verified
device" and "owner proof with no device proof" (owner-token-only, the
bootstrap caller). The design denies the second one view snapshots, patches
and streams.

What slice 1 needs from part 1 is one request extractor,
`LocalPrincipal { owner: OwnerProof, device: Option<DeviceContext> }`, built
from `local_host::owner_proof` and `DesktopIdentity::authenticate`. Both exist
in `f3cb0922`. If they are not public to the new services when slice 1 starts,
slice 1 exports them. It adds no admission logic.

| Operation | Local owner with verified device | Local owner, no device proof | Shared bearer (another Mac), loopback or remote | Paired phone |
|---|---|---|---|---|
| HostSettings Get/Watch | yes, full (credentials redacted) | no | no (no settings wire today) | no |
| HostSettings Patch, RememberChatPick, Activation | yes | Activation only (headless bootstrap, CLI path) | no | no |
| DevicePresentation (self) | yes (its own record) | no | no | no (later: own pairing ID, DEVICE-IDENTITY decision 4) |
| Connections List/Watch | yes, redacted | no | no | no |
| Connections Upsert/Test, relay | yes | no | no; a relay cannot be chained | no |
| Work Watch/SetInterest | yes | no | no | no |
| ReviewMarks Get/Watch/Patch | yes | no | yes, only for checkouts admitted in this host's catalog (canonical containment, symlink escape refused) | no |

Agent-internal consumers (S8–S12, S17 phone starts) read the in-process
snapshot. That is not wire access, so PHONE-DEFAULTS-HOST holds with no phone
grant. Tool calls that edit settings indirectly must come from a local-owner
caller. An MCP credential carries no settings, connection or presentation
authority.

### 3.3 Credentials and the relay

**Credential store.**

- The agent stores credentials (decided, §7.1). `List`, snapshots, logs and
  errors carry only `{credential_kind, present, state, last_verified_at}`,
  where `state` is `ok`, `needs_re_entry` or `unverified`.
- `Upsert` accepts raw token material only on the local-owner TLS channel. The
  agent writes it to `connection-credentials/<id>` with `create_new`, 0600 and
  an atomic replace, as `C/remote/connect.rs:170-202` does today.
- **Keychain refs.** No `keychain:` refs exist today, so Stage 4 builds only
  a bound. The agent looks up the same service and account using a
  non-interactive Keychain query with a 5 s caller deadline. A failure or timeout sets
  `state: needs_re_entry` with a redacted reason, and the relay refuses that
  connection's calls with "Re-enter token". A relay call never waits on the
  Keychain past the bound.

**No host pinning in Stage 4 (decided).** The relay attaches the bearer for
the configured endpoint, as v6's client does today, with no new visible flow
or row label. Residual risk is unchanged from v6: a replaced or misconfigured
endpoint receives the bearer, and the Tailscale or SSH transport is what
protects it on the path. Host pinning is recorded as future work with
remote-listener TLS (§7, skipped).

**Relay rules.**

- The relay replaces C3 to C6. In `C/remote/client.rs`, `RemoteAgentBackend`
  gains a relay endpoint mode: connect to the local agent with
  `gitterm-connection: <id>` and no bearer. The selector uses UTF-8 percent
  encoding for legacy IDs that are not safe in ASCII metadata. RPC code is unchanged.
- The relay layer authorizes the local owner with a verified device, resolves
  the credential, opens or reuses one channel per connection, and forwards
  unary and streaming calls. Streams pass through under HTTP/2 flow control,
  with no extra buffering.
- **HTTP/2 windows are set explicitly on the shared channel.** v6 builds one
  endpoint per backend (`connect_channel`, `C/remote/client.rs:1206-1225` at
  `b5564416`) with tonic's defaults, so each pane's traffic had its own
  connection window. The relay multiplexes up to 256 streams on one
  connection, so its upstream endpoint sets
  `initial_connection_window_size` (16 MiB) and `initial_stream_window_size`
  (1 MiB), and the local agent's relay listener matches them. `relay_bench`
  confirms the values; slice 3 records the final numbers.
- **Inbound metadata is stripped.** `authorization`, `x-gitterm-device`,
  `gitterm-connection`, `x-gitterm-phone-capabilities` and every key not on
  the allowlist are dropped. The agent then adds exactly one `authorization`
  with the connection's bearer. The owner proof and the owner token are never
  forwarded (device identity design).
- **The allowlist is derived, not hand-kept.** Every metadata key an agent
  handler reads is declared as a constant in one registry module (today's
  constants are `REQUEST_CAPABILITY` and `WORKSPACE_UID_SELECTOR` in
  `C/remote/catalog.rs:24,26` and `CAPABILITIES_HEADER` in
  `C/remote/phone/settings.rs:19`; Stage 4 adds `gitterm-stage4` and
  `gitterm-stage4-stores`). Each entry is marked `forward` or `strip`. The
  relay forwards the gRPC protocol headers (`content-type`, `te`,
  `grpc-timeout`, `grpc-encoding`, `grpc-accept-encoding`, `user-agent`) plus
  the `forward` entries. The test `relay_allowlist_derived` scans the agent
  and core sources for metadata reads (`metadata().get`, `get_all`,
  `contains_key`) and fails when a read uses a literal or a constant that is
  not in the registry.
- **Stream cap.** Per device: 256 concurrent relayed streams. At 70 panes the
  worst case is one stream per pane (a pane is a terminal or a chat), plus
  about 2 per connection for catalog watch and attach control, so about 86
  with 8 connections. The cap leaves three times that. At the cap, a new
  stream fails at once with `ResourceExhausted("relay stream limit")`. It is
  never queued and never evicts a live stream. The pane shows its existing
  reconnect state, and the agent logs once per crossing. Unary calls are not
  counted.
- **Measured bar (AGENT-OWNS-ALL).** On the gate machine named in the
  checkpoint, `relay_bench` compares direct and relayed connections to a
  fixture remote agent over loopback (the worst case for relative overhead),
  with 70 relayed streams open and one hot:
  - terminal output: relayed throughput at least 90% of direct over 256 MiB
    of PTY output;
  - terminal output frames and chat events: added p95 latency at most 2 ms
    over direct, timestamped at the fixture and measured at the client;
  - head-of-line check: p95 latency on a quiet stream (one small frame every
    100 ms) while another stream on the same shared channel is hot, at most
    2 ms above the same quiet stream measured direct with the hot stream
    running.

  One run against the mini is recorded alongside it. Missing the bar blocks
  slice 3.
- **Reattach when the local agent restarts or installs.** Relayed streams end
  with `Unavailable`. The client reconnects to the local agent with its
  existing backoff (the C5 3 s cadence). The relay reopens and re-verifies the
  channel, and each pane reattaches by session UID: a terminal re-attaches and
  gets the host's replay, as on a direct reconnect today, and a chat resumes
  its watch from the last cursor. Remote PTYs and chats keep running on the
  host throughout; nothing remote is killed. Input typed during the gap is
  refused with the agent-down status, never queued. An install is a restart.
- The remote host still sees the shared-bearer principal. Ephemeral grants
  are not available, because remote agents have only the shared bearer.

## 4. R4 budgets

Realistic size: 70 panes, about 40 workspaces, a 10,000-event chat, thousands
of chats, about 500 cached issues (431 today, 160 KB), and 40 checkouts with up
to 300 marks each.

| Path | Per-event work | Write size | Fan-out |
|---|---|---|---|
| Chat or terminal event (local) | Zero settings, presentation, Work or marks work. No store is touched per event | 0 | 0 |
| Chat or terminal event (relayed) | One loopback hop; frames forwarded without parsing or buffering beyond HTTP/2 flow control | 0 | The owning pane only. Bar in §3.3 |
| Settings patch (human-paced) | One writer job off the async runtime. Key-splice only the changed top-level groups (`save_desktop_to_keeping` reused), then an atomic replace | file is about 6 KB; bytes of unchanged groups are kept; at most 16 KB, refused above 64 KB | One group delta to `HostSettings.Watch` subscribers filtered by group (1–3 local clients). In-process consumers get an `Arc` snapshot swap. Task launch reads the snapshot with no file I/O, replacing today's per-call read and parse (S7, S8, S11) |
| `RememberChatPick` (per model or effort pick) | One writer job; `chat` group only | about 1 KB group | One `chat` group delta |
| Presentation | Resize frames, scroll and hover stay in memory. A patch is sent at mouse-up, a settled dock event or a selection change, coalesced per shard over 250 ms | one shard: `global.json` (about 4 KB) or one workspace shard (about 2–8 KB). Never all workspaces | Only that device's own stream; the echo is suppressed by request ID. Selection no longer rewrites the catalog document (today `SelectWorkspace` rewrites all of `workspace-catalog.json` per tab switch) |
| Connections | Rare owner edits | `connections.json` at most 16 KB | One row delta to local-owner watchers |
| Relay channel open | One HTTP/2 connection per connection row, reused by every call and stream | 0 | Streams capped at 256 per device (§3.3). The 3 s mirror poll cost is unchanged until Stage 7 |
| Notes | One host-wide scheduler, not per client. It sleeps until the next due job: status 60 s, quiet commit 10 min, push or sync 15 min. Today's 5 s wake loop is removed | git only | A delta only when the notes status text changes |
| `SetInterest` | The client sends it only after the shown key set has been stable for 250 ms. The agent applies at most one per stream per 250 ms (later ones coalesce, last wins), caps a set at 512 keys (refused above), and diffs old against new in O(keys). Newly due keys join the next round | 0 | none |
| Issue titles | One round in flight host-wide, deduplicated across clients. At most 20 due keys from the union of interest sets, with 10 min failure backoff in memory and freshness 1 h / 24 h. With all keys fresh: no CLI call and no timer tick until the earliest due time | one file, about 160 KB, rewritten once per completed round off the async runtime (a few rounds an hour at steady state, each bounded by the 1 h freshness) | Each changed issue goes only to streams whose interest contains it. No per-pane or per-chat polling |
| Review mark toggle | Writer job off the UI thread (today it runs synchronously on the GPUI UI thread, R2) | one checkout shard, at most 300 marks, about 30 KB | Watchers of that checkout only |
| Theme change | One presentation patch | global shard | Redraws affected visible UI. Hidden views defer to the next show |

**Idle budget.** Run the unchanged
`idle_redraw_tests::big_workspace_attention_pulse_budget` after slices 2, 4
and 5. Add a Stage 4 assertion to the same fixture: zero presentation or
settings writes and zero Work deltas during the ten idle seconds.

**Store writes.** Each store has one bounded writer queue (1,024 jobs) on a
dedicated blocking thread, and each batch parses or serializes at most one
shard (or the one issue file). No lock is held across I/O.

## 5. Slices, in order

Each slice is one PR that is correct on its own. A slice that activates a store
also includes, in the same PR:

- the client cutover, and the handoff name in `gitterm-stage4-stores`;
- deletion of the old writer;
- an `old_writers_fenced` test for that handoff;
- a guard in `tests/stage4_state_guard.rs`, modelled on
  `tests/workspace_catalog_guard.rs`, that fails on production use of the
  deleted writers' symbols or file names outside import code.

Every regression test listed must fail when its slice is reverted. Record that
failure against the parent commit.

Each `old_writers_fenced` test covers the same three cases against its
handoff: a GPUI handshake that does not name the handoff is refused when new;
an open session that does not name it is ended at activation (N and K wait
for the writer to drain as described in §2.2); and a launcher
with the agent down reads `stage4-floor.json` and refuses to mount. In all
three, the refused client starts no writer and the active store and the
historical files are unchanged.

| # | Slice | Contents | Regression tests (fail on revert) |
|---|---|---|---|
| 0 | Merge and re-verify | `git merge origin/v6` (never rebase); precondition check (top); re-pin every line reference against the Stage 3 branch head at that time. Doc-only update of this plan | n/a |
| 1 | Contracts and store kernel (dormant) | Proto services and messages; `src/agentd/state_handoff.rs` (helpers moved from Stage 3, behaviour unchanged); store writer, record files, `extra` preservation, receipts with the `pending` state; the `LocalPrincipal` extractor (§3.2); the `gitterm-stage4-stores` floor check and `stage4-floor.json` writer, with an empty floor. Nothing advertised or reachable | `stage4_proto_additive`: an old `HandshakeResponse` and every pre-existing RPC fixture decode unchanged against the new descriptor. `store_preserves_unknown`: raw JSON with unknown keys round-trips through load, patch and save. `shard_write_bounded`: one settings group patch writes only `host-settings.json` and keeps untouched group bytes. `floor_refuses_unnamed`: with a test floor of `{x}`, a handshake naming `{}` is refused and one naming `{x}` passes. `floor_file_corrupt`: a truncated or unreadable `stage4-floor.json` makes the launcher check return "Agent unavailable", not "Update app", and mount nothing. `local_principal_split`: owner-only and owner-plus-device requests are told apart; a forged device proof yields neither device. Stage 3 import tests still pass after the helper move |
| 2 | Desktop settings, presentation, inventory (handoffs D and P) | Agent: import D and P, `HostSettings` with `RememberChatPick`, `DevicePresentation` (part 2 of device identity), seed claim, activation RPC and CLI, agent consumers S8–S12 and S17 on the snapshot, park → presentation. GPUI: S1–S7, S17 and I1–I9, I13 on the service, "Moving settings" state, the Live layout writer and `desktop_store` settings writer deleted, `load_iced_settings` replaced by the snapshot, the `console_expanded` side write removed, the presentation outbox, the generic launcher floor check, Preview on its isolated service or memory transport. Guard: no GPUI symbol for `edit_settings`, `save_view_preferences`, `LayoutStore::save_async`, `save_global_geometry`, `remember_live_source`, the `live-activation.json` writer, the `DeviceViews` writer, or the file names `settings.json`, `layout-`, `remote-workspace-views.json` and `overview-focus.json` | `import_d_split`: a fixture with all settings fields, legacy scalar and split fonts, an unknown key and `chat.last` (lands in group `chat`). `import_p_layouts`: conflicting layout and settings geometry (Live precedence keeps settings; isolated Preview keeps the newest divider), an orphan local layout terminal (one catalog tab added, zero launches) and an ambiguous layout (kept in recovery). `import_p_remote_layout`: a layout for a remote workspace matches on the device-view key into a `remote-<host>-<uid>` shard; its orphan `terminal_sessions` produce a `host-tab-imports/<host>/<uid>.json` file in `catalog-import-legacy` format and zero local catalog tabs. `headless_d_then_p`: `state-activate` without a GPUI root activates D and leaves P `pending` with no seed claimable; `ActivateDesktopState` with a non-default root leaves P `pending` (an empty default root activates P from the settings: `an_empty_default_root_activates_p_from_settings`, `an_empty_default_gpui_root_activates_p`, review fix 2); a later `ActivateDesktopState` with the default root holding `layout-*.json` activates P and imports those layouts; `state-activate --gpui-root PATH` without confirmation changes nothing. `import_d_second_run_noop`: byte-identical stores, with no historical read after activation (the source directory is made unreadable). `import_d_interrupted` and `import_p_interrupted` at staged and at after-rename. `old_writers_fenced` (D and P): Iced against the source root gets busy; a Stage 3 GPUI handshake is refused while connected and when new; a Stage 3 GPUI with the agent down starts no desktop-root writer; the active store is unchanged. `chat_last_host_level`: with `remember_last` on, a GPUI pick followed by a phone start uses the pick; with it off, the default; a defaults edit racing a pick keeps both. `agent_reads_active_settings`: after activation, editing historical settings.json changes no task launch or phone default. `two_devices_independent`: two enrolled local devices patch geometry independently, and a cross-device selector is denied. `settings_principals`: shared bearer (loopback and remote), phone and owner-only callers are denied Patch, with the local owner plus device as positive control. `presentation_no_write_on_resize`: 1,000 resize frames give 0 writes, and mouse-up gives 1 shard write. `presentation_outbox`: patches made with the agent down survive a quit and are applied once, by request ID, on the next launch; a replayed patch that returns `Aborted` is dropped and the agent's shard kept; an outbox over 64 KB drops shards least recently changed first and logs them; an unwritable GPUI root still lets quit finish. `settled_selection_skips_catalog`: a tab switch leaves the catalog revision unchanged. Idle budget plus the Stage 4 assertion |
| 3 | Connections and relay (handoff N) | Agent: import N, `Connections` with `Test`, credential store with the bounded Keychain read, relay layer with the derived metadata allowlist, explicit HTTP/2 windows and the stream cap. Core: `RemoteAgentBackend` relay mode; `resolve_token_ref` reachable only from agent code. GPUI: connect form → `Upsert` and `Test`; `read_remotes` → snapshot; all remote calls (C4–C7) through the relay; `save_remote_connect` and `write_remote_agent_token` unused by the client. Guard: no GPUI path to `remote::token`, `connect::save_*`, `remote-agents.json`, `remotes.json` or `tokens/` | `import_n_precedence`: remote-agents.json beats an embedded row with the same ID, and unknown row keys are kept. `credential_copied_not_moved`: the agent copy is 0600 and the source is untouched. `tokens_not_in_backups`: after import N, a scan of `stage4-sources/`, every receipt and every `extra` map finds no token bytes. `env_ref_needs_re_entry`: an `env:` row imports with `needs_re_entry`. `keychain_never_hangs`: a resolver stub that blocks past 5 s gives `needs_re_entry` within the timeout. `list_is_redacted`: no token bytes in List, Watch, errors or logs (a scan of captured output). `relay_owner_only`: owner plus device succeeds; shared bearer, phone, owner-only and chained relay are denied. `relay_strips_credentials`: a client-sent fake `authorization` and device proof never reach the fixture remote, which sees exactly the agent's bearer and allowlisted keys. `relay_allowlist_derived`: every metadata key the agent's handlers read is either on the forwarding allowlist or on the strip list, and a fixture source that reads an unlisted key makes the scan fail (negative control, §3.3). `relay_stream_cap`: the 257th stream fails with `ResourceExhausted` and the first 256 keep flowing. `relay_cap_slot_freed`: a client stream dropped mid-flight (cancel, client disconnect, and the local agent connection lost then reconnected) frees its slot, so after 256 opens, 256 drops and a reconnect, 256 new streams open and the 257th still fails. `relay_streams`: catalog watch and terminal attach pass through for 60 s with ordered frames. `relay_reattach_after_agent_restart`: restarting the local agent mid-stream leaves the fixture's PTY running, and the pane reattaches and receives the replay. `relay_bench`: the bar in §3.3 (recorded, gating). `missing_endpoint`: an unreachable or replaced endpoint gives a redacted error and the row is kept. `gpui_never_reads_token`: a GPUI fixture with the token file unreadable still connects via the relay. `old_writers_fenced` (N): a slice-2 GPUI (naming `d,p` only) is refused, and remote-agents.json and `tokens/` are unchanged. `n_waits_for_old_sessions`: with a `d,p` session and a queued connection save, N stays inactive, the source files are unchanged and the refusal follows the wait. After the old app drains and quits, retry activates |
| 4 | Work notes and issue titles (handoff K) | **Entry gate: the launchd spike** (below). Agent: `WorkJobs` scheduler (`C/work_notes.rs` unchanged), park-triggered commit inside the Stage 3 park transition, `IssueTitles` one-file store and interest-driven rounds with the `SetInterest` debounce and cap, shutdown drain. Spike failures show in the notes status. GPUI: `work_background.rs` scheduler, notes writer and issue poller deleted; the Work sidebar uses `Work.Watch` and sends shown keys on `SetInterest`; focus picks use presentation (from slice 2). The K floor fences both the notes writer and the issue poller of older builds. Guard: no GPUI use of `NotesWriter`, `work_notes::run`, `issues::fetch_round`, `issues::save` or `issue-titles.json` | `notes_headless`: with no client connected, a dirty `~/Work` fixture (temporary root and bare remote) commits after the quiet period and pushes. `park_commits`: parking a workspace under the notes root requests a commit in-process. `notes_conflict_kept`: a rebase conflict surfaces the existing message and never force-pushes. `notes_env_failure_status`: a push that fails for lack of credentials or PATH shows in the notes status and is retried at the normal cadence. `issue_dedupe_across_clients`: two watchers with overlapping keys give one round and one CLI invocation per key (stub CLI). `issue_fanout_scoped`: a changed issue reaches only streams interested in it. `issue_failure_backoff`: a failed key is not retried within 10 min. `set_interest_bounded`: 100 `SetInterest` calls in 1 s give at most 4 applied sets, and a 513-key set is refused. `import_k_round_trip`: the 431-issue fixture round-trips, and a 20-key round writes the file once. `idle_no_cli`: all-fresh keys over 10 idle minutes (paused clock) give zero CLI calls and zero wakes before the earliest due time. `old_writers_fenced` (K): a GPUI naming `d,p,n` only is refused, and `~/Work` sees no git operation from it and `issue-titles.json` is unchanged. `k_waits_for_old_sessions`: with a `d,p,n` session connected, K activation does not activate and returns the refusal after the wait; once that session disconnects, a retry activates |
| 5 | Review marks (handoff V) | Agent: import V, `ReviewMarks` with checkout-scoped shards and containment checks. GPUI: `shared_marks_writer` and `marks::load_merged` for Live → service; the toggle saves asynchronously and keeps content-change invalidation (`C/review/collect.rs:604-622`). Guard: no GPUI use of `ViewedMarks::save*` or `review-viewed.json` | `import_v_checkout_keyed`: two checkouts, one deleted file and one submodule keep their content IDs; an unmatched path, including a remote-host path, goes to recovery and nothing is sent to another host. `marks_toggle_off_ui_thread`: the GPUI toggle does no file I/O on the UI thread (an I/O probe in the test host). `marks_shared_across_devices`: device A's mark is visible to device B on the same checkout and not on another checkout. `marks_bearer_containment`: shared bearer denied for an unrelated root, a symlink escape and another host's checkout. `content_change_invalidates`: an edited file shows unviewed. `old_writers_fenced` (V): a GPUI naming `d,p,n,k` only is refused, and review-viewed.json is unchanged |
| 6 | Audit | A trace of startup, ordinary use, reconnect, quit, agent down, agent outdated and agent restarted, against isolated roots (`GITTERM_V6_CONFIG_DIR`, `GITTERM_V6_AGENT_CONFIG_DIR`, `GITTERM_GPUI_CONFIG_DIR`). Assert zero client writes under any of the Stage 4 file names, except `presentation-outbox.json` on quit with the agent down, with a negative control (re-enable one deleted writer in a test build, and the trace must catch it). Re-run the idle budget. Tick the Done checklist rows for settings, layout, other desktop state and Work background work | `stage4_trace_client_writes` (with the negative control). Full guard file |

**Slice 4 entry gate: the launchd spike.** Before any slice 4 code merges, run
from the installed launchd agent on the gate machine (not from a terminal):

- a real `git push` of `~/Work` to its remote;
- one `linear` CLI call (an issue lookup).

Record for each: the `PATH`, `HOME`, `SSH_AUTH_SOCK` or git credential helper
the agent saw, the exit code and stderr. A failure is fixed in the agent's
launch environment (the launchd plist or a resolved tool path recorded in host
settings), not by shelling through a login shell. The spike result goes in the
slice 4 PR. In the shipped code, any such failure shows in the notes status
(`notes_env_failure_status`) and never stops the scheduler.

**Slice 4 record (2026-12-17).**

- Parent after merging `origin/v6` (`f601ddd5`) into the slice 3 head
  (`30c660ef`): `965a3a79d39feb4c0d7f0824c77d4810eec956c4`.
- Entry gate passed on the owner's laptop, as reported by the coordinator.
  The installed launchd agent spawned both commands (launchd → agent →
  child). The real `~/Work` push to the `work-notes` SSH remote exited 0
  with “Everything up-to-date”. `linear --workspace truinsights issue view
  TRU-150` returned the issue. The mini has no Linear CLI, so the laptop
  ran the lookup. The coordinator report did not include the exact child
  `PATH`, `HOME`, `SSH_AUTH_SOCK` or raw stderr. The worker used temporary
  roots, a bare Git remote and stub CLI for verification.
- GPUI and the headless CLI activate K after the existing D/P/N activation
  call. Headless P can still remain pending until an eligible GPUI root
  is supplied. The K receipt stays staged during the old-client wait.
  The agent reads the historical issue file only after the drain while
  new older handshakes are excluded.
- Park requests follow a durable local-owner catalog park, including the
  grouped desktop owner edit. The client's in-memory claim for new Work
  is an optional value on that edit and is kept out of the saved workspace.
- Work is local-owner plus enrolled-device only. Interest belongs to a live
  stream and is discarded on disconnect, with the round, fetch backoff and
  file writer shared by that host. The issue file uses the dedicated Stage 4
  writer queue. The GPUI opens a stream only for the shown sidebar. Existing
  Git and Linear jobs run on agent workers, with no Work jobs scheduled by
  chat or terminal events at 70 panes and 10,000 chat events.
- The 13 feature probes and five Stage 4 guard tests exited 0 on the slice.
  They used a bare notes remote and an executable stub for Linear. A temporary
  checkout made from the merged parent ran the feature probes with the
  corresponding slice behavior reverted. That run exited 101 with 0 passed
  and 13 failed.

  | Reverted behavior | Failed regressions |
  |---|---|
  | No agent notes writer with GPUI absent | `notes_headless`, `park_commits`, `notes_conflict_kept`, `notes_env_failure_status`, `shutdown_drains_an_in_flight_notes_push` |
  | No agent-driven issue rounds | `issue_dedupe_across_clients`, `issue_fanout_scoped`, `issue_failure_backoff` |
  | Relaxed interest cap | `set_interest_bounded` |
  | Issue file copy bypassed | `import_k_round_trip` |
  | Five-second issue wake loop restored | `idle_no_cli` |
  | K floor and drain bypassed | `old_writers_fenced_k`, `k_waits_for_old_sessions` |

  Restoring the parent's `work_background.rs` also made
  `gpui_has_no_pre_cutover_writers` fail (guard run exit 101).

- The root workspace build and both format checks exited 0. Root workspace
  Clippy with `-D warnings` exited 0 with and without Excalidraw. The full
  Excalidraw run stopped at ACP fixture readiness timeouts (exit 101).
  The ten ACP tests passed on their Excalidraw rerun (exit 0, four test
  threads). An additional root all-targets run reported an existing
  `await_holding_lock` lint in `crates/gitterm-mobile/tests/phone.rs:309` and
  exited 101.
- The GPUI workspace suite exited 0, with 1,391 shell tests passed and one
  ignored. The 71-pane idle test passed with zero Stage 4 writes or Work
  updates. GPUI Clippy with `-D warnings` and its dependency guard exited 0.
- Coordinator live checks remain:
  - On the laptop and mini, verify headless quiet-period commit and push,
    park-triggered commit, and the 15-minute sync. Check the Work status
    during a Git credential failure and after the normal retry succeeds.
  - On the laptop, display Work and verify a saved and an uncached Linear
    title, then close Work and confirm that title lookups stop. On the mini,
    verify the missing-CLI status when an uncached issue is shown.
  - With an older `d,p,n` app connected, confirm the K wait and refusal.
    Quit the older app, retry, and confirm that it shows “Update app” with
    the agent both up and down. Reopen Work with the K build after an agent
    restart and verify its notes status and issue titles reconnect.

**Slice 5 record (2026-12-17).**

- Parent `02ca3d21fb5655ec2bb456087b65673eab6937f0`. The parent marks
  writer runs from the review pane without an agent session. V uses the N
  lifetime-lease probe and waits for sessions below `d,p,n,k,v`. It verifies
  the catalog source again after the wait, snapshots the original bytes, and
  publishes the active store after the floor and receipt are durable.
- The canonical checkout path keys the shard on the owning host. V uses Stage
  3's `legacy_host_views` and legacy SSH roots to take ambiguous or
  other-host marks into laptop recovery, even where the same path would match
  a broader local grant. Conflicting historical aliases also go to recovery.
  Recent patch receipts survive reconnect, scoped to the principal and
  checkout. A verified local desktop can still review owner-selected task
  worktrees. The bearer must name the owning catalog and pass its current
  checkout and file containment checks.
- Live opens a checkout with Get and sends compare-and-set file changes,
  including the existing prune of files no longer in the worktree diff.
  GPUI queues these changes on the review worker and reloads after a save
  conflict. Preview uses the in-memory review state for the open pane.
  At 70 panes and 10,000 chat events, review marks do no work for chat,
  terminal, or timer events. One toggle sends one file change, writes one
  checkout shard off the UI thread, and publishes only to watchers of that
  checkout. GPUI updates the initiating review pane.
- The agent regression run exited 0 with five passed. Against the parent,
  the retained tests ran in a scratch tree with the corresponding behavior
  reverted. Root exited 101 with five failed. GPUI exited 101 with two
  failed. Restoring the parent's GPUI writer also made the writer guard fail
  with exit 101.

  | Restored or reverted behavior | Failed regression |
  |---|---|
  | No historical marks imported | `import_v_checkout_keyed` |
  | No stored marks returned to another device | `marks_shared_across_devices` |
  | Bearer checkout grant bypassed | `marks_bearer_containment` |
  | V omitted from the activation floor | `old_writers_fenced_v` |
  | V proceeds while an older session or lease can write | `v_waits_for_old_sessions_and_disconnected_writers` |
  | The toggle runs its write callback on the UI thread | `marks_toggle_off_ui_thread` |
  | Viewed state ignores the live content ID | `content_change_invalidates` |
  | Parent GPUI marks writer restored | `gpui_has_no_pre_cutover_writers` |

- The root workspace build, root Clippy with and without Excalidraw, GPUI
  Clippy, and formatting in both workspaces exited 0. The focused Stage 4
  suite passed 91 tests with two ignored, the writer guard passed all five
  tests, and the GPUI review suite passed all 35 tests. The 71-pane idle
  redraw budget passed.
- Implementation `9fe695a26ff5ead6a8e6f11624fb65b7b74169bf` passed the
  pre-commit hooks, including the default root tests. The full GPUI run
  passed outside the sandbox with 1,388 shell tests passed and one ignored.
  The sandboxed run exited 101 on three image tests that use `sips`.
  The full Excalidraw run outside the sandbox exited 101 on
  `repeated_atomic_config_saves_never_restart_stream_or_dirty_unrelated_domains`,
  which saw an extra native callback. Its isolated rerun and all five V
  regressions with Excalidraw exited 0.
- Coordinator live checks remain:
  - On isolated laptop and mini installs, activate V with a fixture for two
    local checkouts, a deleted file, a submodule, and a path belonging to the
    other host. Check the shard, local recovery, and untouched source bytes.
  - With an older `d,p,n,k` GPUI mounted, confirm the wait and refusal,
    including a disconnected old process with an overridden GPUI root. Quit
    it and retry. Verify the older launcher shows Update app with the agent
    both up and down.
  - Open the same checkout on two authorized devices, toggle and clear a
    mark, and verify visibility on reopen. Edit a marked file and check
    that it shows as changed since viewed. Check the other checkout stays
    unmarked and the marks survive an owning-agent restart.
  - Over the laptop relay, verify an admitted checkout on the mini and
    denial for an unrelated or symlink-escaped path. Check that the laptop's
    recovered marks never reach the mini.

**Slice 6 record (2026-12-24).**

- `stage4_trace_client_writes` exited 0 on the slice with zero prohibited
  GPUI writes across Live startup, ordinary use, an agent outage, a restart
  and reconnect, and quit. It also checked a catalog-capable agent with
  the Stage 4 RPCs unavailable. The three roots were isolated and the
  only outbox publication was a mode-0600 `presentation-outbox.json` on
  offline quit. The trace records writable opens and filesystem mutations
  with stacks in the headless client process.
- `stage4_trace_client_writes_negative_control` exited 101 as expected. The
  test-only call to the deleted `settings::save_to` path was detected at
  the temporary-file open and the rename onto `desktop/settings.json`.
- All six tests in `stage4_state_guard` passed (exit 0), including the
  source scan for legacy writers and the pre-D and outbox boundaries.
- `idle_redraw_tests::big_workspace_attention_pulse_budget` exited 0. At
  71 panes over ten idle seconds it recorded 20 attention pulses, two base
  clock ticks and 22 raw spine renders. There were zero owner, shell or
  pane notifications, zero Stage 4 writes, zero GPUI root saves and zero
  Work updates.
- Root and GPUI formatting and Clippy with `-D warnings` exited 0 on the
  slice. Root Clippy with Excalidraw also exited 0.
- The known find-watch flake,
  `repeated_atomic_config_saves_never_restart_stream_or_dirty_unrelated_domains`,
  passed alone (exit 0, one test run).

Stage 4 checkoffs from the master plan's Done checklist at `dcf7b315`:

- [x] `settings.json` — `import_d_split`, `agent_reads_active_settings`,
  `stage4_trace_client_writes` and the restored settings writer control.
- [x] Dock layout, pane sizes and saved terminal inventory —
  `import_p_layouts`, `settled_selection_skips_catalog`,
  `presentation_outbox_survives_quit_with_the_agent_down` and
  `stage4_trace_client_writes`.
- [x] Other desktop state, Stage 4 portion — `gpui_never_reads_token`,
  `marks_toggle_off_ui_thread`, `marks_shared_across_devices`,
  `content_change_invalidates` and `stage4_trace_client_writes`.
- [x] Work background work, Stage 4 portion — `notes_headless`,
  `park_commits`, `issue_dedupe_across_clients`, `idle_no_cli`,
  `stage4_trace_client_writes` and the 71-pane idle budget.

Coordinator live checks on isolated laptop and mini installs can use the
slice 3 relay benchmark and reattach procedure, the slice 4 headless Work
jobs and K refusal checks, and the slice 5 V migration and cross-device
review checks above. On the desktop, also exercise settings and layout,
restart the agent while GPUI is open, then quit during a separate outage
and verify that the pending layout replays on the next launch.

**Rollout and cutover.**

- Slices ship in order, one install each. Each install is one-way once its
  handoff activates (§6.1).
- At the slice 2 cutover, P writes orphan terminals of remote workspaces to
  `presentation-seed/host-tab-imports/<host>/<workspace_uid>.json` in the
  `catalog-import-legacy` format (§2.1), never as local tabs. The coordinator
  then runs `gitterm-v6-agent catalog-import-legacy WORKSPACE_UID FILE` on the
  mini for each file (HOST-OWNS-TABS), where the Stage 3 owner-only import
  checks containment, and records the result in the slice 2 PR. Until then
  those terminals stay in the file, and nothing launches.
- K activates only once no older local client is connected (§2.2).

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
- **Presentation patches are queued, never dropped.** The client keeps at
  most one coalesced patch per shard in memory, so the queue is bounded by the
  shard count (one global shard plus one per workspace, about 41 at realistic
  size). It retries them by request ID on each reconnect, with backoff from
  1 s to 30 s. On quit with patches pending, the quit barrier writes them to
  `presentation-outbox.json` in the GPUI root under the GPUI lifetime lease
  (0600, at most 64 KB). The next launch replays them first and deletes the
  file after their receipts. Revocation of the device discards the outbox
  with a status line.
  - **Above 64 KB.** The quit barrier first drops fields the agent can
    recompute (each workspace shard keeps only its dock tree and sizes), then
    drops whole workspace shards, least recently changed first, until it fits.
    The global shard is kept last. Each dropped shard is logged once with its
    key. At realistic size (about 41 shards of 2–8 KB) the cap is reached only
    by unusually large dock trees.
  - **`Aborted` on replay.** A replayed patch whose `expected_revision` no
    longer matches is dropped and logged; the agent's current shard wins.
    Other errors keep the patch for the next reconnect.
  - **A failed outbox write never blocks quit.** The write is bounded (one
    file, one fsync) and any error is logged; quit then proceeds and the
    pending patches are lost, as a v6 crash mid-save would lose them.
- Relayed remote sessions follow the reattach rule in §3.3.
- Device auth denial clears the cached projection.

## 6. Behaviour changes versus v6

Each change below is required by the master plan, the device identity design or
a recorded coordinator decision. Nothing else changes.

1. **An old local desktop after a handoff.** A GPUI build that does not name
   every active handoff shows "Update app", including while the agent is down,
   through the launcher's `stage4-floor.json` check. A directly launched Iced
   gets its existing busy-lock error. This comes from the device identity
   activation fence and Stage 3 note (3), extended to every handoff (§2.2).
   **Each slice install is one-way.** Once a slice's handoff is active, the
   `.prev` app kept by the installer names fewer handoffs and is refused with
   "Update app". Rolling back means a fix forward, not reinstalling `.prev`.
2. **Edits need the agent.** Settings, connection and Work note changes are
   unavailable while the agent is down. v6 wrote files directly. This comes
   from AGENT-ONLY and the master plan's "Durability, connection edits and
   Work changes require the service".
3. **Work notes run headless, on every host, around the clock.** Commit, push
   and sync of `~/Work` continue with no client open. v6 ran them only while
   the app was open. On the mini this means its agent commits and pushes its
   own `~/Work` clone all day and night, not only when someone has the app
   open there. Two hosts pushing one notes repo already happens in v6 when
   both apps are open. The existing rebase retry handles it, and a conflict is
   surfaced, never force-pushed. This comes from "Headless Work jobs run
   without a viewer" (decided, §7.3). The isolation rule is kept: an
   overridden agent root (`GITTERM_V6_AGENT_CONFIG_DIR`) disables commits, as
   an overridden desktop root did (`S/work_background.rs:33-37`).
4. **Review marks are host-scoped.** They are stored on the owning agent and
   shared by its authorized devices. On a single-Mac setup nothing visible
   changes. Marks a laptop held for another host's checkouts stay in laptop
   recovery and are not moved (decided, §7.4). No such marks exist today.
5. **Presentation is per device.** Geometry, selection and focus are per
   enrolled device, so two desktops on one host no longer share a layout. v6
   had one desktop per host, so there is no visible change.
6. **Preview** uses its isolated service, or memory in fixtures. It no longer
   writes `layout-*.json`, `local-workspaces.json` or its own
   `review-viewed.json`.
7. **Mini chats and terminals go through the laptop agent's relay.** v6
   connects GPUI directly to the mini. From slice 3, every remote call goes
   through the local agent (§3.3), which alone holds the token. If the laptop
   agent is down, remote workspaces show the agent-down state and no remote
   pane can send input. A laptop agent restart or install ends relayed streams
   for a moment. The mini's PTYs and chats keep running, and panes reattach
   when the agent is back (reattach rule, §3.3). In v6, a laptop agent restart
   did not touch mini panes.
8. **Presentation patches made while the agent is down are queued and
   retried.** They are kept as one coalesced patch per shard and written to
   `presentation-outbox.json` if the app quits first (Agent down, §5). v6 wrote
   layout files directly, so nothing was pending.

Kept as v6 (no change):

- issue keys are fetched only when shown;
- the failure backoff stays in memory;
- the commit debounce and cadences;
- connection identity: the ID and endpoint cannot change;
- there is still no delete-connection action;
- phone chat defaults come from the host;
- phones and shared-bearer Macs have no settings access;
- `chat.last` stays host-level: with `remember_last` on, every new chat on the
  host, from the desktop or the phone, starts from the last pick (decided);
- the remote-workspace settings sheet and chats started in a remote workspace
  use the laptop's values, which the client sends (decided).

## 7. Owner decisions (decided by the coordinator, 2026-12-14)

1. **Where connection credentials live: the agent copy.** The agent copies
   desktop `tokens/` files into `connection-credentials/` at import and stores
   future pasted tokens there. `keychain:` refs stay refs, read by the agent
   with the bounded read in §3.3. A failed read shows
   "Re-enter token".
2. **`env:` token refs: marked "needs re-entry".** None exist today. The row is
   imported, refused by the relay, and shown with "Re-enter token" until the
   owner pastes a token.
3. **Headless Work notes: yes.** They run with no client open, on every host,
   as the master plan requires (§6.3).
4. **A laptop's marks for another host's checkouts: recovery only.** No marks
   files exist today, so nothing is lost. They stay in
   `review-marks/recovery.json` on the laptop and are never pushed.
5. **Profiles: read-only.** `profiles.json` is imported as a read-only group,
   with no profile editor, matching v6.
6. **Catalog selection fields: frozen.** After D activates, no Stage 3 client
   can connect (the floor, §2.2), so nothing writes them. Stage 4 clients do
   not use them. P reads them once as a seed source, which on a headless host
   can be long after D. They are removed in the Stage 6 store cleanup, which
   owns catalog schema changes.

Skipped as out of scope:

- a `--replace` re-import mode;
- delete-connection;
- remote desktop enrollment (deferred by the device identity design);
- TLS on the remote agent listener, and host identity pinning with it (a
  `ProveHost` proof and an owner-confirmed pin). Both are future work; the
  relay sends the bearer as v6 does (§3.3);
- moving remote observation (Stage 7);
- PR and phone-delivery settings consumers, and `github-accounts.json`
  (Stage 6);
- STT consumption (Stage 9).
