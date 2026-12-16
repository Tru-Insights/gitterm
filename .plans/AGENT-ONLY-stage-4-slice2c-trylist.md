# TRU-150 · Stage 4 slice 2C: per-path try-list

This is the per-path check for the GPUI cutover onto the agent's settings and
presentation (handoffs D and P). The coordinator runs it in the real app,
because the build sessions have no computer use.

**Status (2026-12-14).** The cutover is **built and on**: this build
sets `CLIENT_STORES = ["d", "p"]`, so every path below is live. Built:
the connect step with "Moving settings" (paths 1–3, 19; with the agent down at launch, path 15, the catalog's "Moving workspaces" window shows first), settings,
theme, fonts, chat picks, guidelines and the `console_expanded` write
through the agent (5–8, 11), the outbox with quit write and replay
(12–14), workspace layouts as shards (9, 10), selection, collapsed
groups and remote views in the device's `global` shard (10, I4–I7),
focus picks (F1), profiles from the agent (S14), and Preview in memory
(18). The pre-cutover writers are deleted, not gated. Run the list on
this build (or later).

## Setup

- `A` = the agent root (`~/.config/gitterm-v6-agent`), `D` = the desktop
  root (`~/.config/gitterm-v6`), `G` = the GPUI root (`~/.config/gitterm-gpui`).
- Before the first launch, record the state to compare against:
  `ls -la A D G`, `shasum D/settings.json D/agent-guidelines.json G/layout-*.json`,
  and `cat A/stage4-floor.json` (it should be missing).
- "No change on disk" means the same size, mtime and hash as the record.
- Agent state: `cat A/stage4-receipt-d.json A/stage4-receipt-p.json A/stage4-floor.json`,
  `ls A/stage4-d A/stage4-p A/stage4-presentation`.

## Paths

| # | User action | How to trigger | On disk | In the agent |
|---|---|---|---|---|
| 1 | First launch after the install | Open the app with D and P not active | D and G unchanged. Keychain: service "GitTerm V6 desktop device" has `trusted-installation` and an item named by the installation ID | "Moving settings" window, then the shell. `stage4-floor.json` lists `d,p`. Both receipts `active`. `stage4-d/host-settings.json` and `host-settings.last-good.json` exist. `stage4-presentation/<device>/` holds `seed-claim.json` and the seed shards |
| 2 | "Moving settings" retry | Stop the agent while the window is up (coordinator only, never from a build session), then start it and press Retry | Nothing written to D or G while waiting | The window shows the agent-down text, then completes on Retry. Only one device record under `stage4-presentation/` |
| 3 | Lock handover (review finding 4) | First launch with a busy desktop: watch that `D/.task-host.lock` is held by the agent, not GPUI (`lsof D/.task-host.lock`) | Never two holders, never none while GPUI is mounted | Activation succeeds on the first try. No "desktop root is busy" error |
| 4 | Relaunch | Quit, open again | Nothing new in D or G | No window. Same device ID (no second directory under `stage4-presentation/`) |
| 5 | Settings edit (owner group) | Toggle terminal log mirroring | `D/settings.json` unchanged | `host-settings.json`: `terminal_log_mirroring_enabled` changes, its group revision +1 |
| 6 | Theme and fonts | Toggle theme; change UI, terminal and chat font sizes | `D/settings.json` unchanged | `stage4-presentation/<device>/global.json`: `theme` and font fields change. Survives relaunch |
| 7 | Chat pick | Pick a model, then an effort, in a new chat | `D/settings.json` unchanged | `host-settings.json` group `chat`, field `last`. A phone chat started afterwards uses the pick (remember_last on) |
| 8 | Guidelines | Workspace settings sheet: guidelines on/off, per-repo off | `D/agent-guidelines.json` unchanged | Group `guidelines` changes |
| 9 | Resize | Drag the sidebar and the bottom panel for several seconds, then release | No writes during the drag; nothing in G | One shard write on mouse-up (global for widths, `ws-<uid>` for regions) |
| 10 | Dock and tab switch | Rearrange panes; switch tabs and workspaces | No `G/layout-*.json` written. No `live-activation.json` or `live-source.json` writes | `ws-<uid>` shard on a dock change. Tab switch: catalog revision unchanged (`settled_selection_skips_catalog`); the selection lives in `global.json` |
| 11 | Bottom terminal | Add a bottom terminal | `D/settings.json` unchanged (no `console_expanded` side write) | `global.json` `console_expanded: true` |
| 12 | Quit with the agent down | Make a resize, stop the agent, quit | `G/presentation-outbox.json` mode 0600, at most 64 KB. Quit finishes promptly | — |
| 13 | Replay on next launch | Start the agent, open the app | `G/presentation-outbox.json` deleted after replay | The resize from path 12 is in the shard, applied once (request ID) |
| 14 | Agent down while open | Stop the agent with the app open | Nothing written to D | Resizing and pane switching still work. A settings edit fails with "Settings changes need this Mac's agent, which is not available. Start it and try again." Presentation patches are queued and retried (1–30 s) |
| 15 | Agent down at launch | Stop the agent, open the app | Nothing written to D or G | The catalog connect runs first, so the catalog's "Moving workspaces" window shows (not "Moving settings"), with the agent-down text ("This Mac's agent did not answer…" or the agent-unavailable reason) and Retry. Nothing mounts Live until Retry succeeds; it restarts the app, which then connects to the settings with no window. "Moving settings" shows only when the catalog answers and the settings step fails |
| 16 | Older app after activation | Open the installer's `.prev` app | Nothing written | "Update app" (launcher floor check), also with the agent down |
| 17 | Iced against D | Launch Iced (legacy) | Nothing written to D | Its existing busy-lock error (the agent holds `D/.task-host.lock`) |
| 18 | Preview | Launch Preview (`--preview`) | No `layout-*.json`, `local-workspaces.json` or `review-viewed.json` written to Preview's root | Preview's presentation stays in memory |
| 19 | New installation ID | Restore the agent root from a backup that has another installation | Keychain unchanged until trusted | The window says the agent has a new installation ID and offers to trust it. Nothing is sent before that |
| 20 | Agent refuses to start | Corrupt `A/stage4-d/host-settings.json` (on a copy) and start the agent | `host-settings.unreadable-<time>.json` kept | The agent starts on the last good copy and logs a warning. With no last-good copy, the error names `gitterm-v6-agent state-activate --repair` |
| 21 | Fresh install (review fix 2) | First launch with an empty G (no `layout-*.json`) but a `D/settings.json` with a theme and font sizes | Nothing written to D or G | `stage4-floor.json` lists `d,p`; `stage4-receipt-p.json` `active`. `global.json` holds the old theme, fonts and widths; layouts start at defaults. A theme change is saved and survives relaunch |
| 22 | Rename and relaunch (review fix 3) | Arrange a workspace's panes, rename it, quit, open again | No `G/workspace-identities.json` written | `global.json` `workspace_identities` maps the new layout key to the old. After relaunch the panes, tabs and bottom terminals are as arranged |
| 23 | Resize, quit with the agent down, relaunch (review fix 1) | As paths 12–13, but look at the app before the replay is answered | `G/presentation-outbox.json` as in 12 | The relaunched app shows the resize at once (it reads the replay before mounting), and the next dock change does not undo it |

## Automated coverage

- On the branch: `desktop_enrollment_client` (paths 1, 4, 19, agent down),
  `launcher_floor_refuses_before_mounting` (paths 15, 16), and the
  slices 0–2B fix tests (path 20 and the agent side of paths 1–3).
- GPUI (fake agent): `presentation_no_write_on_resize` (path 9),
  `presentation_outbox_survives_quit_with_the_agent_down` and
  `an_aborted_replay_keeps_the_agents_shard` (paths 12–13),
  `owner_edits_fail_loudly_with_the_agent_down` (path 14),
  `settings_edits_split_into_presentation_and_owner_groups` (paths 5–7),
  `presented_layout_uses_the_shard_and_never_the_file` (paths 9–10, dock).
  Core: `settings_held_by_the_agent_are_never_read_or_written` (paths 5,
  8, 11: no write to `D`).
- Review fixes: `the_next_launch_reads_the_outbox_replay` (path 23),
  `an_empty_default_root_activates_p_from_settings` and
  `an_empty_default_gpui_root_activates_p` (path 21),
  `live_rename_restart_keeps_layout_key_and_pane_hints` (path 22),
  `an_aborted_patch_lands_after_one_refresh` and `a_repeated_abort_backs_off`
  (path 14, presentation retries).
- With the cutover: `settled_selection_skips_catalog` (path 10), the GPUI
  half of `old_writers_fenced` (`agent_down_connect_writes_nothing`), the
  idle budget with the Stage 4 assertion, and `tests/stage4_state_guard.rs`
  (every GPUI crate and the binary since review fix 5).
