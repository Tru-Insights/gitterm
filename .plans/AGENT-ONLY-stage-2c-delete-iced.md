# TRU-150 · Stage 2(c) plan: delete the Iced runtime

Plan only. No production code changes in this commit.

**Baseline.** origin/v6 at `3a4208fc` (#496), with PR #498 (1(b), `2e1c894f`)
and PR #499 (1(d), `67116f3f`) merged into it in a scratch worktree. Both PRs
are still open. Merged in either order, they conflict in `Cargo.toml`,
`crates/gitterm-core/Cargo.toml`, `gpui/crates/shell/Cargo.toml`,
`gpui/crates/shell/src/local_agent.rs`, `task_host_mirror.rs`,
`task_host_mirror_tests.rs` and `src/agentd/server.rs`. The Cargo conflict is
between 1(b)'s new core feature `agent-host` and 1(d)'s new feature
`legacy-iced-host`. Whoever merges second resolves those conflicts. **This
plan assumes both merged.** Re-run the inventory checks in §1.4 on that merged
v6 before building.

Scope comes from the master plan, "Stage 2 · Retire Iced". Stage 2(a)'s
retirement gate (#491), 2(b)'s packaging (#495), `src/iced_retirement.rs`,
`src/bin/gitterm-agent/desktop_install.rs`, `scripts/install-gpui.sh` and the
ICED-RETIRE-SCOPE behaviour are already shipped and **stay**. They detect and
retire an *installed* `GitTerm V6.app`, so they must keep matching the
`gitterm-v6` / `gitterm-v6-bin` / `GitTerm V6` process names after the source
is gone.

---

## 0. Decisions needed before the build

**D1 · Windows and Linux artifacts (blocks commit C4).** GPUI builds only on
macOS: every GPUI dependency in `gpui/Cargo.toml` is under
`cfg(target_os = "macos")`, and so is `gpui/src/main.rs`. The Iced
`gitterm-v6` binary is the only desktop build for Windows and Linux. Deleting
`src/main.rs` therefore withdraws it. The master plan says "verify replacement
packaging before withdrawing the legacy Windows artifact", and 2(b) chose to
keep the Windows/Linux jobs for this reason. What exists today:

- The repo has **no GitHub releases** (`gh api repos/Tru-Insights/gitterm/releases`
  returns 0). The only tags are `v1.0.0` and `v1.0.1`. `build.yml` (tag
  trigger) has never run.
- Windows ships only as the `windows-build.yml` workflow artifact
  (`gitterm-v6-windows-x86_64`), built on every v6 push. Linux has never
  produced an artifact.

Options:

- **A (recommended): withdraw without a desktop replacement, by owner
  amendment.** Before deleting, tag the last commit that has Iced
  (`iced-final-v6`), so the legacy desktop can still be built from source.
  Replace the Windows Iced job with a Windows build of the agent (commit C1),
  which keeps the cross-platform compile signal. Drop the Linux and Windows
  matrix rows from `build.yml`. This amends master plan line 699 and the 2(b)
  row "Keep the Linux and Windows release names…".
- B: hold 2(c) until GPUI ships on Windows and Linux. That is a separate
  project and has no plan. Iced's ~88k lines stay compiled until then.
- C: keep Iced for non-macOS behind `cfg` and delete only the macOS paths.
  Rejected: almost all the code stays, and so do both dependency trees.

**D2 · V5 first-launch import (behaviour change, confirm).**
`src/config_import.rs` (V5 → V6 import) and `src/v5_pickup.rs` (continue a V5
conversation) exist only in Iced. GPUI, core and the agent have no V5 import;
`grep GITTERM_V5_CONFIG_DIR` finds only env scrubbing. Recommendation:
**retire them with Iced.** Every Mac in use already has a V6 config. The
alternative is to move the import into the agent as
`gitterm-v6-agent import-v5`, which is new work outside this stage.
`AGENTS.md` ("the one sanctioned read of V5 state") changes either way.

---

## 1. Inventory (from the code)

Targets: root `[lib] gitterm` (`src/lib.rs`), `[[bin]] gitterm-v6`
(`src/main.rs`, Iced) and `[[bin]] gitterm-v6-agent`
(`src/bin/gitterm-agent/main.rs`). No crate in `gpui/` or `crates/` depends on
the root package. GPUI and mobile depend on `gitterm-core`, `gitterm-browser`
and their own crates. Who uses what was traced from `crate::` and `gitterm::`
paths, including nested `use crate::{…}` groups. It then follows each module
transitively from three roots: the agent bin, `tests/*.rs` and `examples/*.rs`.
**`#[path]`, `include!`, `include_str!` and `include_bytes!` across crates were
traced separately (§1.3). They matter more than the module graph.**

### 1.1 Modules only `src/main.rs` declares (Iced binary crate)

| Module | Users besides `main.rs` | Disposition |
| --- | --- | --- |
| `config.rs` (2517) | `tests/settings_facade.rs` via `#[path]`. GPUI `app_menus.rs` reads its text (`APP_NAME`). Holds the Iced `WorkspacesFile` writer and `stage_a_tests` / `stage_a_lock_tests`. | **Delete** after C3 ports its historical-format tests. The decoder that is kept is core's `workspace_config::WorkspacesFile<C>` + `workspace_document` + `desktop_store`. |
| `source.rs` (400) | `tests/remote_leaf_parity.rs` via `#[path]` | Delete with that test (the wire contract stays covered by `crates/gitterm-core/tests/remote.rs` on the same `remote_fixture`). |
| `theme.rs` (514) | GPUI `shell/src/theme.rs` test reads its text (`iced_colors`) | Delete after C2 freezes the colours. |
| `tab/` (agent.rs 854, claude_launch_tests.rs 453, mod.rs 108) | `tab/agent.rs` includes `tests/native-chat/native_chat_agent.rs` | Delete, with `native_chat_agent.rs`. |
| `webview.rs` (1193) | `examples/html_render_webkit_smoke.rs` via `#[path]` | Delete with the example. |
| `config_import.rs` (918), `v5_pickup.rs` (437) | none | Delete (D2). |
| `baseline_tests.rs` (1966) + `stage45/` (~6.9k) | none (TRU-274/284 Iced traces). The fixtures they recorded are read by core tests. | Delete the Iced tests. **Keep every fixture** under `tests/fixtures/`. |
| `phone_panel_tests.rs`, `shutdown_tests.rs`, `review_collect_tests.rs` | none | Delete. |
| `services.rs`, `events.rs`, `hover_bounds.rs`, `plan_limits_view.rs`, `chat_rank.rs`, `work_prs.rs` (4508), `work_issues.rs` | none | Delete. |
| `excalidraw.rs`, `log_server.rs`, `markdown.rs`, `plans_viewer.rs`, `chat_overview.rs`, `chat_summary.rs`, `editor.rs`, `workspace_bar.rs` | none (1–8-line re-exports of core) | Delete. |

### 1.2 Root library modules (`src/lib.rs`)

**Kept: reached from the agent bin, the integration tests, or both:**
`agentd/` (25k), `chat_facts`, `chats`, `delegations`, `guidelines`,
`harness/`, `iced_retirement` (macOS; the agent's install route uses it),
`issue_titles`, `review`, `review_pane` (+ `assets/review_pane.{css,js}`),
`shutdown` (minus its Iced executor, below), `task_mcp`, `tasks` (the
`tasks.json` decoder the agent and the 1(b) handoff use), `turn_snapshots`,
`workers`, `workspace_overview`, `worktree_follow`, `merge_plan`,
`pr_watch` (tests), and the `gitterm_browser` re-exports.

**Kept because examples that stay use them:** `codex_runner`, `plan_limits`,
`task_worktree` (`delegation_smoke`, `codex_runner_smoke`,
`worker_delegation_smoke`).

**Kept because core compiles the files (§1.3), even though no root code uses
them:** `worker_prs.rs`, `workspace_repos.rs`. Their unit tests run only in
the root lib (core mounts them `not(test)`, and the tests use the root-only
`crate::agentd`). Keep `pub mod worker_prs; pub mod workspace_repos;` in
`src/lib.rs` as their test host. Moving them into core is a separate refactor.

**Deleted: no user once `main.rs` is gone:**

| Module | Why it goes |
| --- | --- |
| `codex_review`, `gh_identity` | 3-line facades, no users |
| `resource_watch` (188), `work_notes` (71), `work_documents` (342), `usage` (134) | Iced adapters. Core keeps the shared logic and runs `tests/support/usage_parity.rs` itself. |
| `jev` (1621) + `examples/jev_rank_smoke.rs` | Used only by Iced `chat_rank.rs`. GPUI's Find builds its own Jev request (`find_sidebar.rs:770`). Keep `tests/fixtures/jev/` (cheap; prune later if wanted). |
| `chat_page` (206) | Used only by `tab/agent.rs` and the two WebKit examples deleted below. **`assets/agent_chat.html` stays** (see §1.3). |
| `codex_exec`, `html_render` | Facades reached only through `chat_page`. Move `html_render`'s one test (`legacy_harness_event_still_deserializes`) to `src/harness/mod.rs` tests. |

**Edit:** `src/shutdown.rs` implements `iced::Executor`, the only Iced
reference in the kept lib. Delete `Executor` (users: `main.rs` and
`shutdown_tests.rs`, both deleted). Keep `pub use gitterm_core::shutdown::*`.

### 1.3 Cross-crate includes into root files (must survive)

| Root file | Included by | Disposition |
| --- | --- | --- |
| `src/worker_prs.rs`, `src/workspace_repos.rs`, `src/workspace_overview.rs` | `crates/gitterm-core/src/lib.rs` `#[path]` (the runtime code GPUI uses) | **Keep in place.** Update the core comments that say "tests remain in Iced" to "in the root crate". |
| `src/tasks/store_tests.rs`, `src/worker_process/tests.rs` | core `tasks/store.rs`, `worker_process.rs` | **Keep.** (`src/worker_process.rs` itself is a 1-line facade nothing else uses; delete the facade and keep `src/worker_process/tests.rs`.) |
| `assets/agent_chat.html` | **core `remote/phone/phone_http.rs:105` serves it to phones**, plus GPUI `chat/appearance.rs`, `chat/review/tests.rs`, `shell/app_menus.rs` tests | **Keep.** It is live runtime for the agent's phone listener. |
| `src/main.rs` | GPUI `shell/src/dialogs.rs` (help inventory test), `shell/src/app_menus.rs` (13 `ICED` section reads) | Freeze into literals in C2, then delete. |
| `src/config.rs` | GPUI `app_menus.rs:810` (`APP_NAME` text) | Freeze in C2. |
| `src/theme.rs` | GPUI `shell/src/theme.rs:325` (`iced_colors`) | Freeze in C2. |
| `tests/native-chat/native_chat_{phone,process,acp,history,claude,support}.rs`, `tests/claude-process/*`, `tests/support/{remote_fixture,usage_parity}.rs`, `tests/fixtures/**` | core, harness, GPUI | **Keep.** Only `native_chat_agent.rs` goes (Iced `tab/agent.rs` was its only user). |
| `assets/agent-guidelines.md`, `plans-viewer.html`, `html_render.js`, `html_frame_guard.js`, `excalidraw/`, `phone/`, `vendor/`, `icon.*` | core / GPUI / bundler | **Keep**, except `assets/icon.ico`: its only user is the `build.rs` winres block, so delete it with that block if D1=A. (GPUI tests use `icon.iconset/`, which stays.) |

### 1.4 Tests, examples and scripts

| Item | Disposition |
| --- | --- |
| `tests/remote_connection_handlers.rs` (`include!("../src/main.rs")`) | Delete |
| `tests/state_lock_startup.rs` (runs `CARGO_BIN_EXE_gitterm-v6`) | Delete (it tests the Iced binary's lock refusal; GPUI and agent lock tests stay) |
| `tests/settings_facade.rs` + `support/{iced_named_work,desktop_store_parity,settings_characterization}.rs` | Port to core goldens in C3, then delete |
| `tests/remote_leaf_parity.rs` | Delete with `source.rs` |
| `tests/iced-chat/` (`c10.rs` included by `main.rs`; two `.mjs` page checks), `tests/check_live_turns.py`, `tests/check_delegation_cards.py` | Delete (Iced chat-tab checks; nothing in CI runs them) |
| `tests/html_render_chrome.mjs`, `tests/review_pane_selection.cjs` | Keep (they read kept assets) |
| `examples/claude_webview_test.{rs,html}`, `pi_webview_test.{rs,html}`, `copy_markdown_webkit_smoke.rs`, `html_render_webkit_smoke.rs`, `jev_rank_smoke.rs` | Delete (wry/tao/muda spikes, Iced `webview.rs`) |
| The other 13 examples (agent, harness, phone, delegation smokes) | Keep |
| `crates/gitterm-core` feature `legacy-iced-host` (1(d)) gating `harness/pi/runtime.rs` (370) and `remote::ssh_sessions::collect_remote_sessions` | Delete the feature and both gated items. Their only callers are `tab/agent.rs` and `services.rs`. |
| `scripts/check-gpui-deps.sh` `legacy-iced-host` check; `tests/check-gpui-deps.sh` case for it | Remove that check and its negative case. Keep the `iced` lockfile check in `gpui/Cargo.lock`. |

Re-check on the merged v6 before C4: no file in `crates/` or `gpui/` may
`#[path]`/`include*!` a file on the delete list (one `grep -rn` over
`'#\[path\|include_str!\|include_bytes!\|include!'` in `crates gpui/crates
gpui/src` whose targets resolve into `src/`). Also rerun the module trace;
the scratch scripts are reproducible from this section.

### 1.5 Root `Cargo.toml`

- Remove `[[bin]] gitterm-v6`. `default-run` stays `gitterm-v6-agent`.
  Update `description`.
- Remove the dependencies used only by Iced: `iced`, `iced_term` (and with it
  the `../iced_term_fork` sibling), `muda`, `wry`, `rfd`, `similar`,
  `syntect`, `pulldown-cmark`; dev `tao`; build `winres` (D1=A). Then trial
  removal of `axum` and `schemars`: no root source names them, but `rmcp`
  macros may expand to them. Keep either one if the build fails. Keep
  `objc2` (`iced_retirement.rs`, `desktop_install.rs`) and fix its comment.
  Keep `image` and `tokio-tungstenite` (kept tests/examples use them). Moving
  dev-only crates to `[dev-dependencies]` is skipped.
- Remove `legacy-iced-host` from the `gitterm-core` features. Keep
  `agent-host`.
- Keep `stt` and `excalidraw`. `excalidraw` becomes a pass-through to core's
  `content::excalidraw`; that keeps the Excalidraw gates meaningful. `stt`
  keeps compiling whisper into the agent, which has no user of it until
  Stage 9. That is build time only and outside this stage.
- `build.rs`: drop `gitterm-v6` from the Info.plist `rustc-link-arg-bin` list
  (Cargo rejects a link arg for a bin that doesn't exist). Keep it for
  `gitterm-v6-agent` (ICED-RETIRE-SCOPE: the agent keeps its microphone
  string). Drop the `winres` block (D1=A).

**Estimate.** About **88,000 lines deleted** across the files above (main.rs
alone is 56,069). About 300–600 lines added (C2 literals, C3 goldens, the
guard). `Cargo.lock` loses the Iced/wgpu/winit tree. Root test count falls by
roughly 470 (`main.rs` 265, `stage45`+`tab` 84, `config.rs` 51, `work_prs.rs`
46, `baseline_tests.rs` 26, plus small modules). Record the exact before/after
counts in the PR.

---

## 2. What must keep working

| Must keep working | How it is kept | Check |
| --- | --- | --- |
| Agent binary | Nothing it reaches is deleted (§1.2). `shutdown.rs` loses only the Iced executor. | `cargo build --bin gitterm-v6-agent`. GPUI CI builds it as `GITTERM_V6_FIXTURE_AGENT` and runs the GPUI tests against it. |
| GPUI build | C2 freezes the four Iced-source reads before C4. No GPUI dependency changes. | Full GPUI gate (§4). |
| Historical `workspaces.json` decoder | Core `workspace_config` / `workspace_document` / `desktop_store` (Stage 3 imports through these). Core already has the Stage A tests: ten `workspace_uid_*` tests in `workspace_document.rs` and `stage_a_*` in `desktop_store.rs`. | C3 adds core goldens for the Iced-written byte shapes now pinned only in root tests (§3, C3). |
| Historical `tasks.json` decoder | Root `src/tasks.rs`, core `tasks/`, the 1(b) `agentd/task_store_handoff.rs`, `tests/fixtures/stage45/tasks/old.tasks.json`, all kept | Root + core tests unchanged |
| Stage A tests | Core and GPUI Stage A tests are untouched. Root `config.rs` Stage A tests test the **Iced writer** (startup seed on an Iced load, Iced save lock timeout, Iced retention of unobserved rows). C3 checks each historical-format assertion is covered in core; the writer behaviour goes with the writer. | Name each deleted Stage A test and its core counterpart in the C3 commit message |
| Windows/Linux artifact story | D1 | C1 CI run on the branch, before C4 |
| Excalidraw build | Root feature kept as pass-through; core excalidraw code and tests unchanged; GPUI has its own feature | `cargo clippy --features excalidraw -- -D warnings`, `cargo test --features excalidraw` |
| Installed-Iced retirement (2(a)/2(b)) | `iced_retirement.rs`, `desktop_install.rs`, `install-gpui.sh`, `verify-gpui-bundle.sh` ("Legacy Iced entry found"), `tests/gpui-bundle-scripts.sh` kept | Those tests stay green |
| Phone chat page | `assets/agent_chat.html` kept | core `phone_http` tests |

---

## 3. CI, scripts and docs

| File | Iced reference today | Replacement |
| --- | --- | --- |
| `.github/workflows/ci.yml` | Clones `iced_term_fork`; root fmt/clippy/test compile Iced | Remove the clone step. The steps are unchanged; they now build the agent, lib and core. |
| `.github/workflows/windows-build.yml` | Clones the fork, LLVM for whisper, `cargo build --release --bin gitterm-v6 --features stt`, uploads `gitterm-v6.exe` | D1=A: C1 adds `cargo build --release --bin gitterm-v6-agent` next to the Iced build and proves it on a branch run. C4 removes the Iced build, the fork clone and the exe upload. Keep LLVM while default `stt` compiles whisper. Upload the agent exe only if the owner wants it as an artifact (default: none). |
| `.github/workflows/build.yml` | Windows/Linux matrix builds `--bin gitterm-v6`; the macOS job clones the fork ("agent still shares the root manifest with the retained Iced target") | D1=A: delete the `build` matrix job; remove the fork clone from `macos`. The macOS GPUI zip is unchanged. |
| `scripts/bundle.sh`, `bundle-gpui.sh`, `install-gpui.sh`, `verify-gpui-bundle.sh` | Already GPUI-only (2(b)); the installer and verifier name Iced only to retire or reject it | No change |
| `scripts/check-gpui-deps.sh`, `tests/check-gpui-deps.sh` | `legacy-iced-host` check; "GPUI dependency leaked into gitterm-v6" | Remove the `legacy-iced-host` check and its negative case. Keep the rest. |
| `.githooks/pre-commit` | root clippy/fmt/test (compiles Iced) | No change |
| `AGENTS.md` | Project ("built with Iced"), Architecture (single-file `src/main.rs`, supporting modules, WebView surfaces, `iced_term`), Persistence (V5 import line; dev-launch example `cargo run --bin gitterm-v6`), Workspaces (`App`), Iced Conventions, Build ("Windows and Linux continue to ship the explicit Iced target"), CI Gates (`TabKind` allow) | Rewrite those sections for the agent + GPUI layout and remove the Iced-only rules. Keep the agent-kit section untouched (re-render only if `agent-workflow.config.json` changes; it names no Iced). |
| `.agent-workflow/overlays/skills/{build,lint,pr-ready,test}.md` | iced_term_fork sync, "retained Iced baseline", `--bin gitterm-v6` | Edit the overlays and re-run the kit install to regenerate `.agents/skills/*`. Never hand-edit the rendered files. |
| `README.md`, `BUILD.md`, `ARCHITECTURE.md`, `gpui/README.md`, `docs/PERFORMANCE_TUNING.md` | Iced build/run instructions, the fork, Windows/Linux Iced builds | Replace the current instructions. Point to `iced-final-v6` for the legacy desktop. Rewrite or retire `ARCHITECTURE.md`, which describes the Iced Elm loop. |
| `tests/fixtures/*/CALLERS.md`, `README.md` | Name Iced callers | Mark the deleted callers "retired in 2(c)". Keep the fixtures. |
| `.plans/`, `design/` | Historical | No change |

The fork repo `Tru-Insights/iced_term` stays. GPUI does not use it, and
`../iced_term_fork` is no longer needed for any build.

---

## 4. Commit order

Every commit passes the **root gate**: `cargo fmt -- --check`,
`cargo clippy -- -D warnings`, `cargo clippy --features excalidraw -- -D
warnings`, `cargo test`, `cargo test --features excalidraw`. It also passes
the **GPUI gate**, the ci.yml "GPUI" steps verbatim: `tests/check-gpui-deps.sh`,
`scripts/check-gpui-deps.sh`, `scripts/check-agent-only-host-apis.sh`,
`scripts/check-claude-host-boundary.sh`, GPUI fmt, GPUI clippy
`--workspace --locked --all-targets -D warnings`,
`tests/gpui-bundle-scripts.sh`, `scripts/bundle-gpui.sh`,
`scripts/check-gpui-terminal-host.sh`, and the GPUI tests with
`GITTERM_V6_FIXTURE_AGENT`. Use real exit codes; do not pipe them through
`tail`.

0. **Precondition.** #498 and #499 are on v6. D1 and D2 are recorded in
   `agent-only.md`. Tag `iced-final-v6` on that v6 commit (owner pushes the
   tag).
1. **C1 · CI replacement first** (D1=A). `windows-build.yml` also builds
   `gitterm-v6-agent`. Prove it with `workflow_dispatch` on the branch. If the
   agent does not build on Windows, stop: report the errors, then either gate
   them or reduce the job to `cargo check -p gitterm-core -p gitterm-browser`.
   That is an owner call. (~+5 lines)
2. **C2 · Freeze the GPUI tests that read Iced source.** In `dialogs.rs`,
   `app_menus.rs` (the 13 `ICED` sections + `APP_NAME`) and `theme.rs`
   (`iced_colors`), replace each `include_str!` extraction with literal
   expected values. In the same commit, keep one temporary assertion per test
   that the literal equals the old extraction, so the freeze is proven
   against the current Iced source. GPUI gate. (~+200/−40)
3. **C3 · Port the historical-format tests to core.** New
   `crates/gitterm-core/tests/historical_workspaces.rs` (or additions to
   `desktop_store.rs` tests) with byte goldens taken from the root tests:
   the named-work bytes and roots, `core_workspace_dtos_preserve_iced_serialized_bytes`,
   park helpers, the remote-session save sequence, field order and omission
   rules, no-edit byte identity, unknown fields at
   document/workspace/tab/bottom-terminal/repo level, and
   `tru274_live_local_sessions…`. Put new goldens under
   `tests/fixtures/core/persistence/`. Temporarily keep the root tests, with an
   added check that each golden equals the Iced DTO output, which proves the
   goldens. Move `html_render`'s harness test to `src/harness`. For each
   `config.rs` Stage A test, name its core counterpart in the commit message
   or state "Iced writer only". Root + core gates. (~+300)
4. **C4 · Delete the Iced runtime.** One commit, because the binary, its
   modules, the Iced dependencies and the workflows that build `--bin
   gitterm-v6` must go together. It removes: `[[bin]] gitterm-v6`,
   `src/main.rs`, everything in §1.1, the deleted lib modules in §1.2, the
   `shutdown::Executor`, the tests/examples in §1.4, the C2/C3 temporary
   cross-checks, the root Iced tests that C3 replaced, the §1.5 Cargo edits,
   `build.rs`, and the ci.yml/build.yml/windows-build.yml Iced steps and
   fork clones. Both gates. (~−87,000)
5. **C5 · Remove `legacy-iced-host`.** Core feature, `harness/pi/runtime.rs`,
   `collect_remote_sessions`, the two check-script cases. Both gates.
   (~−420)
6. **C6 · Guard + docs.** The §5 guard and the §3 doc/overlay edits, with the
   kit re-render. Both gates.

C4 is big but mechanical: review it with the gates plus the §1.4 re-check,
not line by line. If a reviewer wants it smaller, split off a C4a first that
deletes only the Iced-only examples and integration tests from §1.4. They
compile on their own, so C4a passes while `main.rs` still exists.

---

## 5. Guard

Add `tests/no_iced_runtime.rs` to the root crate, so it runs in `cargo test`,
the pre-commit hook and CI. It reads files under `CARGO_MANIFEST_DIR` and
parses TOML with the existing `toml` dependency. It fails if:

- root `Cargo.toml` declares any `[[bin]]` other than `gitterm-v6-agent`, or
  `src/main.rs` exists;
- root `Cargo.toml` or any `crates/*/Cargo.toml` names a dependency
  `iced`, `iced_*` or `iced_term`, or `gitterm-core` declares a feature
  `legacy-iced-host`;
- root `Cargo.lock` contains a package `iced` or `iced_*` (the root lockfile
  covers core, browser and mobile);
- any `.github/workflows/*.yml` contains `--bin gitterm-v6` followed by a
  non-`-` character, or `iced_term_fork`.

The checks are small pure functions over strings. A unit test feeds each one
a fixture string containing the forbidden item and asserts it is detected (the
negative control). The existing `scripts/check-gpui-deps.sh` still keeps Iced
out of `gpui/Cargo.lock`.

---

## 6. Risks and behaviour changes

**Behaviour changes (name them in the PR):**

1. The Iced desktop can no longer be built from v6. Installed copies are
   still detected, quit and retired by the 2(a)/2(b) routes.
2. Windows/Linux desktop builds stop (D1).
3. The V5 first-launch import and V5 conversation pickup are gone (D2).
4. The TRU-181 one-time carry-over of settings from `instance-*/config.json`
   into `settings.json` is gone (Iced `config.rs` only). All live installs
   ran it long ago. Before C4, check what GPUI and the agent do when
   `settings.json` is missing and state it in the PR (not verified for this
   plan).
5. The last Pi chat runtime is gone (`pi::runtime`, Iced only after 1(d)
   retired the GPUI Pi path). Pi history stays visible in Find (core `chats`).
6. Iced-only features with no GPUI counterpart end with Iced: the open-file
   ceiling watcher (`resource_watch`) and Iced's Jev ranking (GPUI has its
   own).

**Risks:**

| Risk | How to verify |
| --- | --- |
| A file core or GPUI includes by path gets deleted. Found so far: `worker_prs.rs`, `workspace_repos.rs`, `workspace_overview.rs`, `tasks/store_tests.rs`, `worker_process/tests.rs`, `agent_chat.html` (phone runtime), and `main.rs`/`config.rs`/`theme.rs` (GPUI tests) | The §1.4 re-check before C4. The GPUI gate compiles GPUI tests, so run it in full, not root only. |
| The agent does not compile for Windows (never built there) | The C1 branch run before anything is deleted |
| Root lib `pub` items used only by `main.rs` remain as dead code (rustc can't see across the crate boundary) | Skipped in 2(c). A follow-up can find them by temporarily making lib modules `pub(crate)` and reading the `dead_code` warnings. |
| A deleted Iced test was the only cover for a core behaviour | C3's mapping. Where a root test calls core through a facade (`usage`, `work_documents`, `worker_process` facade), confirm the core test exists before deleting, or move the test into core. |
| 1(b)/1(d) merge resolution changes the inventory (new uses of Iced files, feature names) | Re-run §1.4 on merged v6 |
| Stage 3 (`…stage-3-agent-owns-the-workspace-cata`) edits `src/config.rs` and `src/config_import.rs` (1–3 lines each) | If Stage 3 merges first, C4 deletes those files anyway. If it merges after, it takes the deletion. Stage 3 depends on the 2(a) gate, not on 2(c). |
| `axum`/`schemars` turn out to be needed by `rmcp` macros | Trial removal in C4; keep on build failure |
| Windows CI loses the whisper/LLVM signal if the job is cut down to a check | Keep LLVM while default `stt` builds whisper |
| Docs and skills still say "run the Iced baseline" | The C6 grep: `rg -n -i 'iced' AGENTS.md README.md BUILD.md .agent-workflow` shows only retirement and history mentions |

**Not in this stage:** moving `worker_prs`/`workspace_repos`/`workspace_overview`
into core, pruning fixtures, pruning dead `pub` items in the lib, moving
dev-only crates to `[dev-dependencies]`, Windows/Linux GPUI, and moving `stt`
into the agent (Stage 9).

---

## 7. Build record (2026-12-14)

**Owner decisions.** D1 = A: Windows and Linux Iced desktop builds are
withdrawn; `windows-build.yml` builds the agent (it built on Windows first
time, run 49443303563, so addition 6's fallback was not needed). D2 = retire:
the V5 first-launch import and V5 conversation pickup are deleted with Iced.

**Tag.** `iced-final-v6` goes on `b6cb87751c51ef444ed192d05330e300be90806d`
(origin/v6 at the start of the build), with the `iced_term` fork at
`261234b14952d9607ae9298db2e33f11733e9248`. BUILD.md records both. The
coordinator creates the tag at merge. The name was `v6-iced-final` until review: it matched `build.yml`'s `v*` tag
trigger, so pushing it would have run the old release workflow at that
commit and published a GitHub release. The tag must not start with `v`.

**Named behaviour changes** (§6, as built):

1. The Iced desktop no longer builds from v6; installed copies are still
   retired by the 2(a)/2(b) routes.
2. No Windows or Linux desktop build (D1).
3. The V5 first-launch import and V5 conversation pickup are gone (D2).
4. The TRU-181 settings carry-over from `instance-*/config.json` is gone.
   Checked before C4: with no `settings.json`, the agent starts, serves and
   uses defaults (run with an isolated HOME and config dirs), and GPUI Live
   maps `LoadState::Missing` to defaults (`gpui/crates/shell/src/lib.rs`;
   `theme::tests::startup_settings_fixture_applies_light_and_missing_uses_defaults`
   covers the reader). Neither creates the file. The agent's task host
   printed a "read settings ... No such file" warning about four times a
   second in that state; fixed in this stage (a missing file is silent
   defaults).
5. The last Pi chat runtime is gone; Pi history stays in Find.
6. Iced-only features end: the open-file ceiling watcher and Iced's Jev
   ranking.

**Deviations from this plan.**

- `src/review_collect_tests.rs` stays: the kept `src/review_pane.rs`
  `include!`s it.
- Dependencies removed by the build (addition 7): also `image`, which no
  kept root target uses. `axum` and `schemars` were not needed by `rmcp`.
  Root `Cargo.lock` lost 417 packages and gained none.
- `chat_page`'s tests: the history ones moved to core `chat::history`, the
  page ones to the phone page test (same `assets/agent_chat.html`); the
  clipboard-IPC test covered Iced-only IPC and went with it.
- `ARCHITECTURE.md` and `docs/PERFORMANCE_TUNING.md` described only the Iced
  desktop; both are retired to pointers at the tag.
