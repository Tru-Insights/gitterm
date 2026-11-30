# TRU-274 startup and shutdown

## Diagnosis and changes

The supplied macOS sample captured 2,320 of 2,327 startup samples in `read`,
under `live::prepare_with_progress -> backup::verify`. Both the backup manifest
and backup creation's `tasks.json` worktree-exclusion document were passed to
`serde_json::from_reader(File)`. Serde's byte iterator caused a syscall per
byte. Both now use `BufReader` through the same JSON reader. Copying and SHA-256
verification already use 64 KiB chunks. The regular-file checks, no-follow
opens, completion marker, hashes, durability and serialized output are unchanged.
This shared-core change gives Iced identical output; no Iced source changed.

Before the window, Live also loads the desktop documents, validates tasks,
checks any prior shutdown identities and browser ownership, verifies or creates
the activation backup, records activation, and loads GPUI layouts. Desktop,
task, activation and layout loaders use whole-file reads and slice parsers.
Desktop decoding preserves unknown fields, so its additional decoding is
intentional. Task admission and host loading remain separate validation steps;
recovery reads tasks only when a prior marker exists. Iced does not perform
GPUI's activation-backup verification. That verification is retained.

After the window, GPUI invisibly mounted every unloaded Work sidebar, even with
Files/Git selected or sidebars collapsed. Each independently loaded the global
transcript index, task document, saved facts, documents and per-repository Git
overview. The render path now loads only mounted Work sidebars. Task navigation,
attention, labels and rosters use the existing host/roster task snapshot so they
remain available with Work closed. Workspace membership is projected during
that existing background roster read, keeping filesystem path resolution off
the render thread. No file cache was added. A two-workspace headless
regression verifies zero collapsed-sidebar loads, working task navigation, and
one load when the active Work sidebar is opened.

The PR index reader also performed a second catch-up/facts pass after
`read_live_chat_index` had already done it. The second pass used an empty hosted
set, scanning active conversations that Iced leaves to their live writers.
It has been removed. A synthetic transcript regression verifies hosted chats
are skipped and unhosted chats still save their discovered PRs. Git/gh polling
cadences are unchanged. The PR owner still rebuilds its index on its existing
refresh rounds; this change adds no cross-round index cache.

Native macOS termination called GPUI's `App::shutdown` directly, bypassing the
shell lifetime barrier. Cleanup after `Application::run` cannot cover AppKit's
process exit. The shell now installs a native platform quit callback that calls
the same idempotent `lifetime::shutdown` used by menu Quit and last-window close.
It prepares entities, drains saves and reapers, checks browser release, then
removes the marker before native termination. Tests exercise that exact callback,
including a save longer than GPUI's 200 ms future timeout and a repeated native
request. A subprocess exit without destructors leaves the crash marker intact.
Panic unwinding also keeps the marker and skips orderly drains; ordinary early
startup errors still release ownership. Timeout/error paths retain the marker.

The Work-maintenance drain waited for `notes_serial`, held across periodic
probe/status/commit/push work. A notes push can take 120 seconds; the old barrier
could therefore spend its 15-second timeout on a periodic job Iced excludes
from quit completion. Quit now stops new notes work without waiting for a
periodic probe/status job, but still waits for a commit or push in flight, as
Iced does (Iced marks only Probe/Status as periodic). Notes are already saved files. Focus writes and dirty issue-title saves
still drain; a regression holds the notes mutex while verifying both saves and
unchanged note bytes. Terminal I/O joins/child reaping, task-host writes and
reapers, browser release, chat drains and desktop-store saves are retained.
Named barrier phases now log elapsed time to identify remaining slow phases.

## Backup scope and size

The backup walks all top-level state, not just an allowlist. It includes
`tasks.json`, `chat-meta/`, `delegations/`, settings/workspaces, profiles,
remote/token configuration, snapshots, plans, briefs, captures, PR/review state,
limits and the released browser profile. Unknown regular state files are copied
too. Symlinks are recorded without following them. Registered worktree paths
are metadata only; their contents are excluded by directory identity. Locks,
instance directories, caches, models, temporary/staging files, sockets and prior
backups are skipped. Files are copied byte-for-byte and independently hashed.

The placeholder fixture contains 25,165,912 copied file bytes (about 24 MiB):
an 8 MiB task document with ignored placeholder data, 2,048 files of 4 KiB under
each of `chat-meta/` and `delegations/`, plus minimal desktop documents.
Its manifest has 4,116 entries and about 772 KiB. Real user files were not read;
their size is unknown. `[live-startup] verified backup` reports entry count,
copied file bytes and elapsed time on future launches without another file pass.

## Headless measurements

Debug builds on the same machine, four Cargo jobs, owned worktree target,
temporary HOME/config directories, no native application launch:

| Work | Unbuffered baseline | Buffered |
| --- | ---: | ---: |
| First Live prepare, including verified backup creation | 3.295 s | 0.890 s |
| Repeat Live prepare, including complete backup verification | 0.347 s | 0.189 s |
| Saved-desktop shutdown, no busy periodic job | 0.660 ms | 0.368 ms |

The baseline temporarily restored only the two original unbuffered parses;
the same ignored headless benchmark exercised actual `admit` and lifetime
completion in each run. Shutdown has no buffering-dependent change: those small
differences are noise. The separate periodic-notes regression measured
255.026 ms for a modeled 250 ms in-flight old mutex wait, versus 0.591 ms for
the new save drain while that mutex remains held. This isolates the removed
wait from required persistence.

Run the synthetic large-config fixture explicitly:

```sh
CARGO_TARGET_DIR=/placeholder/checkout/target/tru274 nice -n 10 scripts/cargo.sh test \
  --manifest-path gpui/Cargo.toml -p gitterm-gpui-shell --locked --offline -j 4 \
  live::tests::synthetic_large_config_prepare_and_shutdown_timing \
  -- --exact --ignored --nocapture
```

The core large-manifest test counts actual underlying file reads and checks the
bound `ceil(manifest_bytes / 8192) + 2`, then verifies identical manifest bytes.
The measured 3,640,129-byte manifest required 446 underlying reads.
Timing is diagnostic; this read-count bound is the deterministic regression.

No physical Cmd-Q/Dock/logout, installed-app timing or real CPU profile was
collected. The supplied startup sample establishes the blocking read cause;
the extra post-window scans and notes wait are demonstrated by code paths and
headless regressions. Their share of the reported 500% CPU burst and actual
user shutdown latency remains unmeasured.

## Verification environment

Checks use offline Cargo, four build jobs, an owned worktree target and
temporary HOME/config roots. No app, installed browser or real provider CLI is
launched. The root workspace build/tests and both root and complete GPUI
workspace Clippy checks (`-D warnings`) pass. Core runtime/trust tests pass
(1,179 unit tests and 14 integration/trust tests; four existing ignored cases).
Both formatting checks pass. The timing fixture is intentionally ignored in
normal runs and was run explicitly.

The final shell run passes 1,134 unit tests and seven trust tests, with only the
explicit timing fixture ignored. All final command exit codes are zero:

```text
scripts/cargo.sh test --manifest-path gpui/Cargo.toml -p gitterm-gpui-shell --locked --offline -j 4 -- --test-threads=4
scripts/cargo.sh test -p gitterm-core --features runtime,codex-trust --locked --offline -j 4 -- --test-threads=4
scripts/cargo.sh clippy --manifest-path gpui/Cargo.toml --workspace --locked --offline -j 4 -- -D warnings
scripts/cargo.sh clippy --locked --offline -j 4 -- -D warnings
scripts/cargo.sh test --locked --offline -j 4 -- --test-threads=4
scripts/cargo.sh build --locked --offline -j 4
scripts/cargo.sh fmt --all -- --check
scripts/cargo.sh fmt --manifest-path gpui/Cargo.toml --all -- --check
```

One intermediate shell run overlapping other builds/tests timed out in
`task_host_tests::live_writes::tru274_chat_launches_preserve_composer_and_ui_launch_selects_worker`.
It passes in the final full run; no timeout was relaxed.

The first sandboxed shell run could not signal its owned fixture PTYs. These
tests failed with `Operation not permitted` and passed outside that sandbox:

```text
center_tests::explicit_terminal_close_reaps_and_hidden_exit_updates_title
chat::tests::quit_route_drains_a_closed_slow_child_before_platform_termination
task_host_tests::launch_tests::close_tests::a_final_worker_pane_closes_after_its_result_went_out
task_host_tests::launch_tests::close_tests::closing_an_adopted_task_pane_stops_its_task
task_host_tests::launch_tests::f1_task_host_cleanup_stops_descendant_after_leader_exits
task_host_tests::launch_tests::launch_publishes_only_after_save
task_host_tests::launch_tests::launch_save_then_attach_failure_leaves_no_child
task_host_tests::launch_tests::shell_adopts_launched_terminal_into_a_pane
task_host_tests::launch_tests::unadopted_terminal_killed_at_shutdown
task_host_tests::live_writes::task_panel_live_stop_all_sessions_and_cancel_queue
```

Sandboxed `nice` also reported a denied priority change; it succeeded on the
unsandboxed test runs. Existing linker compact-unwind and dependency/manifest
warnings are not source Clippy failures.
