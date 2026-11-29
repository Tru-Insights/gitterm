# TRU-274 W6a background parity evidence

Reference: the BG/EV parity audits and go-live decisions D4/1b, D12, D22,
D24, D26 and D27. Iced is unchanged. TaskStore writes remain synchronous.
Only placeholder fixtures, temporary state roots and test-owned children are
used; no application, provider CLI, remote service or real transcript is used.

## Rows

Test names below are prefixed with `tru274_w6a_`. Each listed regression
**failed** against origin/v6 `21f57d99a73907f655360421cfc2169aa68d8af8`.
The origin run backported the tests and test-access-only changes (the idle
setter and visibility for delivery facts/browser labels), with no behavior
fixes: **1 passed, 21 failed**; the passing test is the inert signal-child
entrypoint. BG62 and BG116 were also rerun with their final fixtures and failed.

| Row | Iced reference matched | GPUI change | Named regression (origin result: FAIL) |
| --- | --- | --- | --- |
| BG20 | src/main.rs:26920, :26862 | owner.rs and chat/resume.rs use core owning_workspace before adding a confirmed chat to ownership. Closed/inactive saved workspaces participate. | bg20_confirmed_chat_keeps_its_other_workspace_owner |
| BG33 | src/main.rs:21262, :32894 | Register restored panes for delivery, defer local/remote history until selected; processes remain lazy. Remote running-session attach follows history completion. | bg33_saved_local_history_waits_until_selected |
| BG49 | src/main.rs:9926, :10127, :24361, :24589 | Cwd changes schedule the 1.5-second save; quit captures local and bottom-terminal cwd too. | bg49_cwd_change_is_saved_after_debounce |
| BG54 / EV69 | src/main.rs:23932 | Server completion settles task ingress through core TaskHost::shutdown and removes task descriptors/environment; browser service remains independent. UI receivers are cancelled before normal teardown. | bg54_ev69_task_server_exit_settles_ingress_and_clears_tools |
| BG56 | src/main.rs:20748 | Startup calls core prune_phantom_claude_conversations and persists replacements before restoration/UI reads. | bg56_startup_prunes_and_saves_phantom_claude_refs |
| BG62 | src/main.rs:12062, :24295, :26670 | task_host_progress.rs captures PTY/chat activity, chat phase/line and title text, flushes on the five-second cadence, uses minute/coarse monotonic activity and core update_progress/clamping/no-op persistence. | bg62_pty_output_saves_activity_on_tick |
| BG64 | src/main.rs:19997 | delivery_chats uses each pane's actual remote binding. | bg64_remote_chat_delivery_facts_are_remote |
| BG65 | src/main.rs:18868, :19888, :20090 | Shell observes host changes and refreshes authoritative roster facts immediately instead of waiting for the 15-second poll. | bg65_task_update_refreshes_roster_before_periodic_poll |
| BG77 | src/main.rs:24541, :7952, :40765 | Visible Tasks rail polls the existing Git-view collector at 15 seconds, displays unmanaged rows and routes actions to existing worktree handlers. | bg77_visible_task_rail_reads_unmanaged_worktrees |
| BG78 | src/main.rs:8946, :8965 | Final identity pass calls the existing identity persistence path before terminal teardown. | bg78_quit_saves_last_worker_identity |
| BG79 | src/main.rs:8938; crates/gitterm-core/src/codex_runner.rs:550 | **Deferred product decision**, below. Existing GPUI run-stop policy unchanged. | No test claimed for an unimplemented policy change. |
| BG101 | src/main.rs:23528, :5350 | Bottom terminals use their real terminal-N browser caller and fixed creation label; closing removes that caller from owner sync/release. | bg101_bottom_browser_caller_is_labelled_and_removed |
| BG102 / EV373 | src/main.rs:23949 | Browser completion removes availability, shows the error, clears status/action/active operation, and rejects stale poll/action completions. | bg102_ev373_browser_server_exit_removes_availability |
| BG108 | src/main.rs:14868 | Running parked return queues the shared notification script with exact Back from parked text, excluding NeedsYou and honoring the setting. | bg108_park_return_posts_iced_notification_text |
| BG111 / EV8 signals | crates/gitterm-core/src/shutdown.rs:207; src/main.rs:23792 | Install core's atomic signal handler and poll every 200ms into the existing orderly quit path. Subprocess tests send SIGINT/SIGTERM only to their own children. | bg111_sigint_and_sigterm_drain_orderly |
| BG112 | src/main.rs:9124, :9150, :9161 | Quit saves current cwd through DesktopStore, then performs final dirty-workspace/settings drains. Updates only still-present tab identities so an accepted close cannot be resurrected before its UI completion. | bg112_quit_saves_local_cwd_and_retries_dirty_settings |
| BG116 | src/main.rs:9045, :9221, :2041; crates/gitterm-core/src/shutdown.rs:325 | Capture worker/Codex children after final identity save, log survivors through shared OwnedChild after the host drain; shell logs ordinary/bottom terminals too. | bg116_quit_logs_surviving_children |
| BG125 | src/main.rs:14882 | Selecting a running parked workspace reduces the shared Return intent and retains its existing panes/processes. Stopped parks still require Resume. | bg125_selecting_running_park_returns_existing_chat |
| BG130 | src/config.rs:1257; src/main.rs:9171 | Reaper removes only its own instance directory after host writers/children drain, before releasing ownership. | bg130_quit_removes_only_own_instance |
| EV53 | src/main.rs:13493, :28455, :28658, :28661 | Select/Review invokes shared delivery discovery; missing worktrees are saved as Missing; successful results use the core RecordDelivery reducer and show draft/behind-local-work copy. | ev53_selected_missing_worktree_records_missing |
| EV267 | src/main.rs:30945 | Git snapshots and rail reads feed managed changed/staged counts through core TaskStore::update_progress; checked_at alone does not rewrite. | ev267_worktree_snapshot_saves_task_change_counts |
| IT1 | src/main.rs:24264 | Input with no live state on an Interrupted task marks the session Working and folds Running through the shared task-session signal. Existing blocked/waiting/input gates retained. | it1_input_resumes_interrupted_terminal |

Supplemental tests verify BG102 visible error text with controls off, BG62 chat
phase/line capture, EV53 successful delivery bytes and draft/behind copy,
BG33/D26 stopping an unselected restored remote chat, and BG56 nonfatal prune
write failures with the exact Iced error log.
Existing selected-history, remote-close, delivery, task-panel and worker tests
cover the surrounding contracts. The terminal title regression now explicitly
flushes the five-second progress tick before checking persisted title text.

## BG79 handoff

Matching Iced would remove GPUI's explicit process-group stop and three-second
run wait at quit. That removes an existing GPUI cleanup guarantee and intersects
D4/1b, so no policy is guessed.

1. Match Iced: retain a caller-owned LogWriter, stop/close logging at quit,
   cancel/drop the runner (its child has kill-on-drop), and rely on the
   surviving-writer startup barrier for descendants.
2. Keep GPUI: retain process-group stop and its bounded run wait, documenting
   this as an approved quit-policy difference.

Neither option is implemented by this lane.

## Ownership boundary

W6b's git_view.rs has only two adapters: a snapshot completion call feeding
managed-task counts, and a read adapter exposing that existing collector to the
Tasks rail. No changes to pr_live.rs, work_sidebar.rs, usage.rs,
view_preferences.rs, workspace_settings_sheet.rs or window-title logic.

## Verification

All commands use `nice -n 10`, builds use `-j 4`, targets stay under the
worktree, and `TMPDIR` is under `/private/tmp`. Process tests use a temporary
HOME/config root and unset provider-home overrides. The final process checks
run outside the filesystem sandbox so they can inspect/signal their own test
children. No application was launched, and no tests were ignored or weakened.

| Check | Result |
| --- | --- |
| Named row and supplemental shell tests (`--lib tru274_w6a_`) | Exit 0: 27 passed, 0 failed; 1058 filtered out. |
| Whole GPUI shell lib suite | Exit 0: **1085 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 156.46s**. |
| GPUI chat tests | Exit 0: 292 passed, 0 failed; doc tests also pass. |
| Root `cargo test -j 4` | Exit 0; workspace unit/integration/doc tests pass, existing ignored tests retained. |
| Root `cargo build -j 4` | Exit 0. |
| Root `cargo clippy -j 4 --all-targets -- -D warnings` | Exit 0. |
| GPUI `scripts/cargo.sh clippy -j 4 --manifest-path gpui/Cargo.toml --all-targets -- -D warnings` | Exit 0. |
| Root and GPUI `cargo fmt -- --check`; `git diff --check` | Exit 0. |

The initial whole-shell runs exposed receiver-lifetime/remote-attach defects,
which were corrected, plus fixture timing and sandbox/process-environment
issues. The final suite uses four test threads and finite fake children.
Origin proof uses an archive of the stated base in `/private/tmp`, the same
temporary fixtures, and test-access changes only. Baseline failures are
expected (exit 101); the inert signal-child entrypoint is not a row regression.

Required whole-suite command:

```sh
nice -n 10 scripts/cargo.sh test -j 4 --manifest-path gpui/Cargo.toml -p gitterm-gpui-shell --lib
```

It ran with `RUST_TEST_THREADS=4`, `TMPDIR=/private/tmp/gitterm-tru274-w6a/tmp`,
an isolated temporary HOME/config root, and `CARGO_TARGET_DIR` set to this
worktree's `target/gpui`.
