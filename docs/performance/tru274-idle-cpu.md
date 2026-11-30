# TRU-274: headless idle work measurements

Status: safe reductions implemented; the complete row-only rendering objective
is **not met** for running delegation cards. No installed-app CPU measurement
was taken. The app was never launched. These counters cannot establish that
GPUI's CPU is below Iced's.

## Fixture and measurements

`idle_redraw_tests::live_like_running_roster_idle_measurement` uses GPUI's
TestPlatform, an isolated placeholder catalog, the real Shell/sidebar/chat
wiring, three running roster clocks started two minutes ago, and an adopted,
hidden deferred terminal. TestPlatform automatically draws on demand. The
Shell render-entry counter observes those draws; forced test draws are outside
the measurement interval. There are no native windows or provider processes.

The baseline was captured before changing rendering. Over six simulated timer
seconds (300 advances of 20ms, with matching wall sleeps):

| Counter | Before | After |
| --- | ---: | ---: |
| Window draws / Shell render entries | 12 | 7–8 |
| Shell notifications | 0 | 0 |
| Sidebar renders | 12 | 0 |

The final isolated run had draws `[1, 1, 2, 1, 1, 2]` per simulated second.
Rendering/test execution adds wall time to the sleeps, particularly with the
full suite running concurrently. The assertion bounds draws by elapsed wall
seconds plus boundary frames. A separate deterministic chat test advances six
clock values and asserts **zero transcript renders and zero ChatView
notifications**, then verifies that a real content update invalidates the cache.

The file phase runs the production PR refresh and worker readers every five
virtual seconds, plus saved bar/roster readers every fifteen seconds, for sixty
virtual seconds. It uses a fake PR client and placeholder JSON. The baseline
runs the identical readers with parsed-result reuse disabled. The after pass
warms the cache once and asserts that all per-path counters remain unchanged.
The counters count loader reads and, for these valid existing files, parses;
missing files count a read attempt and no parse.

| Placeholder path | Before reads/s | Before parses/s | After reads/s | After parses/s |
| --- | ---: | ---: | ---: | ---: |
| `workspaces.json` | 0.600 | 0.600 | 0 | 0 |
| `tasks.json` (including delegation records) | 0.533 | 0.533 | 0 | 0 |
| `chat-meta/claude-placeholder-chat.json` | 0.467 | 0.467 | 0 | 0 |
| `chat-meta/codex-placeholder-chat.json` (absent) | 0.267 | 0 | 0 | 0 |
| `chat-meta/pi-placeholder-chat.json` (absent) | 0.267 | 0 | 0 | 0 |
| `merge-plans/placeholder-chat.json` | 0.267 | 0.267 | 0 | 0 |
| `pr-watch.json` | 0.267 | 0.267 | 0 | 0 |
| `github-accounts.json` (absent) | 0.200 | 0 | 0 | 0 |
| `remote-agents.json` | 0.067 | 0.067 | 0 | 0 |
| **Total** | **2.933** | **2.200** | **0** | **0** |

These are fixture rates at the existing reader cadences, not filesystem traces
of the user's data. Metadata checks and directory enumeration still occur.

## Changes and visibility

- Roster labels retain separate entities. The existing single 500ms activity
  timer batches their updates and notifies only changed displayed text. It no
  longer notifies ChatView for a roster-only tick. Seconds-resolution labels
  usually publish once a second; labels below a minute retain their existing
  tenths formatting and 500ms sampling. Incidental typing/hover paints still
  sample the current value. Order, dismissal and timestamp formatting are kept.
- The Work sidebar uses GPUI's cached view boundary at its existing full size.
  The transcript has a separate, cached entity when it contains no running
  delegation-card clocks. Actual chat notifications invalidate it. Existing
  manual eviction tests now explicitly notify after mutating retained state;
  their disclosure and replay assertions remain intact.
- Parsed-file caches belong to the consuming Shell, sidebar or Live PR service,
  and run only inside explicit synchronous background-read scopes. Every lookup
  checks metadata. Unix keys include device, inode, ctime and mode as well as
  mtime/length, detecting atomic replacements with restored mtime and length.
  Missing files are invalidated when created; failures and reads whose metadata
  changes during loading are never retained. No new persistence is introduced.
- Shared-core loaders opt in only inside those scopes. **Iced's output remains
  identical**: no Iced source was changed, and its unscoped loaders still execute
  their original parsing, validation, errors and writes. GPUI error labels are
  preserved too. Git/provider polling intervals are unchanged.
- The existing fifteen-second Shell saved-fact publication is retained. Besides
  the bar, it invalidates Find data and drives connection retries; comparing only
  the bar projection cannot prove that suppressing this publication is invisible.

## Remaining blocker

Running delegation-card summaries also call `state_text(now)` inside the
transcript. Caching the entire transcript in that case freezes a visible elapsed
clock. A regression test covers that case, and the implementation deliberately
keeps that transcript uncached and publishes its clock changes on the existing
timer. Thus Shell scaffolding still renders on frame demand, and running cards
can still cause transcript layout/paint. The requested guarantee that only the
clock's row repaints has not been established for that case. Per-row boundaries
need a further design that preserves intrinsic heights, folds, scroll anchoring
and every displayed clock. Do not mark this task complete on these numbers.

## Verification

Toolchain: rustup Rust 1.100.0. All builds use the worktree's `target/tru274`,
`--offline`, `-j 4`, and `nice -n 10`. The sandbox refuses `setpriority`, so
`nice` reports `Operation not permitted` even though Cargo proceeds. A macOS
linker warning about the test binary's large unwind section is also present.
Neither warning is presented as a passing runtime CPU check.

Commands use isolated `GITTERM_V6_CONFIG_DIR` and `GITTERM_GPUI_CONFIG_DIR` paths
under `/private/tmp`. No installed configuration is needed.

```sh
export PATH=$HOME/.cargo/bin:$PATH
export CARGO_TARGET_DIR="$PWD/target/tru274"
export GITTERM_V6_CONFIG_DIR=/private/tmp/placeholder-verification-v6
export GITTERM_GPUI_CONFIG_DIR=/private/tmp/placeholder-verification-gpui
nice -n 10 cargo test --offline --manifest-path gpui/Cargo.toml -j 4 \
  -p gitterm-gpui-shell --lib idle_redraw_tests -- --nocapture --test-threads=1
nice -n 10 cargo test --offline --manifest-path gpui/Cargo.toml -j 4 \
  -p gitterm-gpui-shell --test file_read_cache --test codex_trust
nice -n 10 cargo test --offline --manifest-path gpui/Cargo.toml -j 4 \
  -p gitterm-gpui-shell -p gitterm-gpui-chat -- --test-threads=4
nice -n 10 cargo clippy --offline --manifest-path gpui/Cargo.toml --workspace -j 4 -- -D warnings
nice -n 10 cargo build --offline --manifest-path gpui/Cargo.toml --workspace -j 4
cargo fmt --manifest-path gpui/Cargo.toml -- --check
cargo fmt --manifest-path crates/gitterm-core/Cargo.toml -- --check
```

Final check results:

| Check | Result | Exit |
| --- | --- | ---: |
| GPUI workspace and shared-core Clippy, `-D warnings` | pass | 0 |
| GPUI workspace build | pass | 0 |
| GPUI and core format checks | pass | 0 |
| Chat suite | 310 passed | 0 |
| Shell suite | 1,133 passed, 10 sandbox failures, 1 existing ignored test | 101 |
| Idle fixture tests | 3 passed | 0 |
| Cache and trust integration tests | 2 + 7 passed | 0 |

The combined shell/chat Cargo command exits 101 because of the shell failures.
Iced's application suite, optional feature combinations, Windows execution,
native visual QA and installed CPU sampling were not run.

The cache's shared-source tests run through a GPUI integration target, like the
existing trust tests. They cover reuse, replacements, deletion, invalid JSON,
racing writes, scope unwinding, and unscoped bypass. Testing `gitterm-core`
directly via the GPUI manifest is rejected because it is a dependency rather
than a workspace member; that rejected command exited 101.

Sandbox-only failures observed in the shell suite (all report process inspection
or signalling `Operation not permitted`):

- `center_tests::explicit_terminal_close_reaps_and_hidden_exit_updates_title`
- `chat::tests::quit_route_drains_a_closed_slow_child_before_platform_termination`
- `task_host_tests::launch_tests::close_tests::a_final_worker_pane_closes_after_its_result_went_out`
- `task_host_tests::launch_tests::close_tests::closing_an_adopted_task_pane_stops_its_task`
- `task_host_tests::launch_tests::f1_task_host_cleanup_stops_descendant_after_leader_exits`
- `task_host_tests::launch_tests::launch_publishes_only_after_save`
- `task_host_tests::launch_tests::launch_save_then_attach_failure_leaves_no_child`
- `task_host_tests::launch_tests::shell_adopts_launched_terminal_into_a_pane`
- `task_host_tests::launch_tests::unadopted_terminal_killed_at_shutdown`
- `task_host_tests::live_writes::task_panel_live_stop_all_sessions_and_cancel_queue`
