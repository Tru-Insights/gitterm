# TRU-274 W6b parity evidence

Reference/base: `origin/v6` = `21f57d99a73907f655360421cfc2169aa68d8af8`.
Iced `src/` is unchanged. Fixtures use temporary directories and placeholder
content. No application, real provider CLI, real transcripts, or external service was
used. D25's in-place terminal font resizing is retained.

The test names below are exact suffixes (searchable with `cargo test w6b_`).
`F` means an assertion failed with these tests transplanted onto the base, using
only test-only introspection helpers. `C` means the base lacks the entrypoint
exercised by the new test and cannot compile that test; this is explicitly not
an observed runtime assertion failure. `P` means already matching on the base.

| Row | Iced reference matched | GPUI change | Named test | Base |
| --- | --- | --- | --- | --- |
| BG4 | `src/main.rs:20719`, `:9132` | Admit refused settings with defaults; retain DesktopStore's refusal to edit bytes; final store drain skips refused settings. | `w6b_bg4_malformed_settings_admit_and_preserve_saved_bytes` | F |
| BG42 | `src/main.rs:24249`; `crates/gitterm-core/src/status.rs:149` | Successful terminal writes dispatch shared `StatusEvent::Input`, including adopted and quick-command terminals, to that session's status. | `w6b_bg42_actual_terminal_write_resets_git_poll` | F |
| BG43 | `src/main.rs:24249` | Input suppresses only HumanInputRequired until the next terminal-title event; chrome and notifications share that reason. | `w6b_bg43_terminal_input_clears_only_needs_input` | F |
| BG86 | `src/work_prs.rs:995` | Remove unlisted watches checked at least 30 days ago; retain listed, invalid/missing-date and future watches. Save with shared WatchFile writer. | `w6b_bg86_prune_unlisted_thirty_day_prs_and_match_iced_writer_bytes` | F |
| BG87 | `src/main.rs:24497` | Fast/focused means Git mode or a selected git diff, including when sidebar collapsed; Files and plain file viewers alone are not focused (`src/main.rs:29636` clears selected_file). | `w6b_bg87_git_focus_is_git_mode_or_selected_file` | F |
| BG88 | `src/main.rs:30025` | Remember focus instants; a gap strictly over 300 seconds dispatches shared Wake for the active session. | `w6b_bg88_focus_gap_over_five_minutes_resets_poll` | C: FocusHistory |
| BG92 | `src/main.rs:24507` | Poll Worktrees every 15 seconds in Git/Worktrees mode, or when its workspace-folder source is missing/stale; unrelated owner notifications do not reload it. | `w6b_bg92_worktrees_ignore_unrelated_owner_notifications`; `w6b_bg92_worktrees_poll_after_fifteen_seconds_without_status_events` | F; C: poll_worktrees |
| BG104 | `src/main.rs:26633`; `src/plan_limits_view.rs:118` | Rate-limit forwarding checks the tab's local workspace and remote binding before touching this Mac's shared limits state. | `w6b_bg104_remote_turn_limits_do_not_replace_local_limits` | F |
| BG105 | `src/main.rs:10649` | Opening Usage starts an immediate Codex observation through the host's shared in-flight slot and writer. | `w6b_bg105_opening_usage_reads_codex_limits_immediately` | F |
| BG119 | `src/main.rs:16941`; `src/workspace_overview.rs:220` | Shared Work reducer chooses visible 15/30-second and hidden 60-second refreshes. Visible rounds keep index/summary current; hidden rounds use Iced's stat-gated refresh, without transcript scans. Collapsed Work is hidden. | `w6b_bg119_hidden_overview_uses_gated_refresh_after_sixty_seconds` | C: WorkSidebar::poll |
| BG121 | `src/main.rs:15244`, `:8650` | Every applied local index syncs all open local Work repo lists, including runtime claims, through Iced's candidate/folding/list rules and DesktopStore. No-op discovery does not save or republish a stale catalog. | `w6b_bg121_index_load_joins_repos_without_opening_work` | C: sync_index_repos |
| BG124 | `src/main.rs:10193` | Publish active workspace document_roots to the shared localhost server at startup/selection/maintenance. | `w6b_bg124_local_routes_follow_active_workspace_document_roots` | F |
| BG129 | `src/main.rs:23484` | Window title uses workspace and active-tab status repo name, plus configured remote machine name or remote id fallback. | `w6b_bg129_window_title_names_remote_machine` | F |
| EV84 | `src/main.rs:29734` | Theme changes regenerate retained local/remote file documents despite unchanged signatures and rebuild native diff appearance; terminal entities survive. | `w6b_ev84_theme_rerenders_open_file_and_preserves_terminal`; review crate `w6b_ev84_theme_rebuilds_open_diff_and_keeps_selection` | F (file); C (review refresh entrypoint) |
| EV168 | `src/main.rs:32030` | Live Edit guidelines uses shared ensure_guidelines_file, then opens the viewer. Preview remains read-only. | `w6b_ev168_edit_creates_missing_guidelines_with_iced_bytes` | F |
| EV292 | `src/main.rs:30548` | Opening a PR disclosure requests an immediate per-PR refresh through the existing 10-second debounce; closing it does not. | `w6b_ev292_open_pr_row_requests_debounced_immediate_refresh` | F |
| EV329 | `src/main.rs:30194`; `src/plan_limits_view.rs:189` | Refresh uses the same Codex read/completion/save path as scheduled observations. Usage also observes host limit updates. | `w6b_ev329_usage_refresh_saves_codex_reading_with_iced_bytes` | F |
| PR17 | `src/work_prs.rs:1316` | ReadyGo for an open workspace selects it and shows Work, expanded. A parked row follows Iced's ordinary resume path. | `w6b_pr17_ready_go_selects_work_sidebar` | F |
| IS2 | `src/work_issues.rs:206` | Already implemented by LiveWork's issue cache writer on this base. No production change required. | `w6b_is2_saved_issue_cache_uses_iced_writer_bytes` | P |
| IS3 | `src/work_issues.rs:216` | Toggle the workspace's collapsed_issue_groups through DesktopStore; publish the saved catalog so subsequent loads keep the fold. | `w6b_is3_issue_group_toggle_persists_per_workspace` | F |
| ST1 | `src/main.rs:37957`, `:10474` | Unindexed saved chats start with repo_dir/dir's checkout name rather than their conversation id; indexed or previously resolved titles remain intact. | `w6b_st1_unindexed_chat_uses_repo_instead_of_chat_id` | F |

Shared runtime source is exposed through gitterm-core's workspace_overview and
workspace_repos modules, following the existing worker_prs source-sharing
pattern. Their Iced host-specific unit tests remain in Iced; GPUI's tests exercise
these dependency builds. No copied runtime implementation or new dependency was
introduced. The supplementary
`w6b_ev84_settings_save_matches_iced_writer_bytes` passes on both versions and
asserts exact bytes against the shared Iced settings writer. PR-watch, guidelines,
issue cache and plan-limit tests likewise compare writer bytes.

W6a-owned files touched only at integration points:

- `task_host.rs`: declare the Usage limits adapter module.
- `task_host_launch.rs`: expose the existing completion method to the adapter and notify observers after completion.
- `task_host_delivery.rs`: gate the existing Claude observation call by its local workspace source.
- `task_host_tests.rs`: include the isolated W6b host regressions.
- `park.rs`: open-workspace ReadyGo selects Work after workspace selection.
- `lib.rs` desktop-store shutdown registration: skip the refused settings writer, retaining workspace draining.

No product decisions are outstanding. Migration/diagnostic exclusions and other
workers' lanes were left alone. IS2 cannot honestly have a failing baseline
regression because it already matches.

## Verification

- Focused shell regressions: `23 passed; 0 failed` (before the final checks).
- Baseline runtime comparison: exit 101 as expected; `2 passed; 17 failed; 0 ignored; 0 measured; 1058 filtered out` (1.79 s). The two passes are IS2 and the supplementary settings-byte check.
- Baseline missing-entrypoint comparison: exit 101 as expected; compiler errors identify missing FocusHistory, poll_worktrees, WorkSidebar::poll, and sync_index_repos. The review baseline also exits 101: ReviewView::refresh_theme is absent.
- Whole GPUI shell lib suite: exit 0. Exact result: `test result: ok. 1081 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 96.13s`.
- Native review theme regression: exit 0; `1 passed; 0 failed; 0 ignored; 0 measured; 37 filtered out` (0.18 s).
- Root and GPUI `clippy --all-targets -- -D warnings`: exit 0 (root 1m 14s; final GPUI 9.19s).
- Root cargo build: exit 0 on the final recheck (1m 20s).
- Root tests: exit 0, including core `1186 passed; 0 failed; 4 ignored`, root main `562 passed; 0 failed; 1 ignored`, and all other targets/doc-tests. Both final format checks exit 0.

The initial sandboxed root run had two process-fixture failures; all 26 process
regressions and then the full root suite passed outside the sandbox. Superseded
shell runs were stopped by explicitly verified PIDs after compatibility fixes;
no processes were stopped by a name/pattern. Compatibility fixes preserve Work
ownership-stage publication and keep the conversation id in unavailable-history
errors. A failed Work load retains the retry gate, and Usage redraws only on a
changed limits file.

All Cargo commands use `nice -n 10`, `-j 4` for compilation, an in-worktree
CARGO_TARGET_DIR and `/private/tmp/tru274-w6b` as TMPDIR; GPUI uses
`scripts/cargo.sh`. The sandbox prints `nice: setpriority: Operation not permitted`
and still executes Cargo; the reported exit codes are Cargo's real results.
No visual app rehearsal was performed (explicitly prohibited).

## Review corrections on faed1ee (F1–F3)

The three named regressions were run together against faed1ee with only their
test additions present: exit 101, `0 passed; 3 failed; 1081 filtered out`.
Each failed at its intended behavioral assertion, rather than compilation.
With the corrections they pass together: exit 0, `3 passed; 0 failed; 1081
filtered out` (0.18 s).

| Finding | Iced reference matched | Correction | Named test and faed1ee result |
| --- | --- | --- | --- |
| F1 | `src/config.rs:1594` uses defaults on refused settings; `src/main.rs:20719` retains that config; `src/main.rs:9835` refuses saves. | Fresh-chat launch-default snapshot maps refused settings to default chat selections, while DesktopStore still refuses writes. Snapshot transport errors still fail. | `w6b_review_f1_malformed_settings_load_fresh_chat_defaults`: faed1ee rejects an empty prompt with `Load chat settings: parse …`; fixed reaches normal `The prompt is empty` validation without starting a provider. Also checks model/effort defaults, refused settings edits and exact malformed bytes. |
| F2 | `src/main.rs:30420`–`:30443` clears the in-flight overview refresh and records completion even when its outcome contains errors. | Carry the visible poll's stamp/mode through the background load; complete a failed refresh using the existing branch rows and the load error, releasing its reservation for the next interval. | `w6b_review_f2_visible_poll_retries_after_task_read_failure`: faed1ee fails `recovered file must be retried on the next visible poll`; fixed retains prior task rows, retries after restoring the temporary tasks file, and clears the error. |
| F3 | `src/workspace_overview.rs:220`–`:234`, `:289`–`:353` discovers once for Full, then measures those owned rows. | After publishing discovery/ownership, use Gated with those freshly discovered rows as `previous`. Their blank stamps force measurement while avoiding a second discovery. | `w6b_review_f3_measured_load_lists_worktrees_once_like_iced`: the existing `work_background::tests::fixture_process` recording git helper counts actual spawned worktree-list commands. faed1ee spawns **2**, Iced **1**; fixed spawns **1** and matches Iced ownership/status. |

The only W6a integration edit in these corrections is the settings-snapshot
match expression inside `chat/controls.rs::load_launch_defaults`. No other chat
implementation, task host/panel, park, lifetime, Iced source, dependency or
configuration changes. Tests use only placeholder data and temporary roots;
no application, provider, screen control, network service or real transcripts.

Correction verification (all Cargo builds use `nice -n 10`, `-j 4`, offline
Cargo, the worktree's `target/`, and `/private/tmp/tru274-w6b` as TMPDIR):

- Root and GPUI format checks: exit 0.
- Root and GPUI `clippy --all-targets -- -D warnings`: exit 0. Root's
  `--features excalidraw` variant also exits 0.
- Root `cargo build`: exit 0.
- Root `cargo test`: exit 0, including core `1186 passed; 0 failed; 4 ignored`
  and root main `562 passed; 0 failed; 1 ignored`, plus all remaining targets
  and doc-tests. The initial sandboxed attempt exited 101 because the
  temporary process fixture's `ps -o pgid` returned no output; rerunning with
  process-probe access passed, without source changes.
- Root `cargo test --features excalidraw`: exit 0, including core `1198 passed;
  0 failed; 4 ignored`, all other targets and doc-tests.
- The whole GPUI shell lib suite was run once after the final code/Clippy
  changes, using `nice -n 10 scripts/cargo.sh test -j 4 --manifest-path
  gpui/Cargo.toml -p gitterm-gpui-shell --lib`: exit 0. Exact result:
  `test result: ok. 1084 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 84.14s`.
  All 1081 faed1ee tests and the three review regressions pass.
