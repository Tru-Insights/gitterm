# TRU-150 · Stage 9 implementation: agent speech-to-text and the final client guard

**Implementation plan, revision 3 with slices 1 and 2 implementation notes.**

### Slices 1 and 2 against the final Stage 8 tree

- The Iced runtime has been retired. Core exposes independent
  `stt-capture` and `stt-inference` features. The root crate's existing
  default `stt` switch now selects inference alone. The GPUI `stt` switch
  still selects both through the shell crate until slice 3. The agent's
  earlier default already linked Whisper through core's combined feature.
- The existing device-identity transport supplies the loopback owner proof.
  Relayed requests and the shared listener receive `PermissionDenied`.
  The shared listener has a denial-only route, and the phone bridge has no
  Dictation route. Only the unrelayed local-owner handshake advertises
  `dictation_v1`. The API uses `DictationClientMessage` and
  `DictationServerMessage` because the shorter names collide with
  tonic's generated service modules.
- `Stage4Host::subscribe_to_host_settings` supplies activation and the
  host settings watcher supplies `stt_enabled` changes. An absent key
  uses the v6 default. Transfer uses the catalog's recorded
  `activation.source` and its saved directory identity. A successful
  receipt prevents checking the historical model again. There is no
  filesystem polling. A newly placed model is checked at startup or
  on an STT settings refresh, and again after a dictation finds that the
  file is no longer the verified one.
- The explicit thread count has no test: whisper-rs has no getter and
  Whisper's own default is the same number.
- Model files live in the agent root's `models` directory. The agent creates
  it with mode 0700 and also accepts an existing directory writable only
  by the agent user. Model copies use the existing regular-file opener,
  streamed SHA-256 helper,
  synced atomic JSON writer, and atomic replacement. A durable pending
  record selects the staging UUID. An interrupted copy restarts at that
  name, and an interruption during activation resumes from the verified
  stage or destination. Trial load runs only for new copies. Slice 0
  still needs to confirm and pin the upstream digest used for labelling.
- Audio sequences start at zero. `Finish` can be followed by `Cancel`
  or by a send-side half-close. Dropping the response cancels the job.
  Very large messages hit the service's decoding cap before an audio
  frame can be allocated. Finite sample validation also happens before
  native inference. Native Whisper and GGML diagnostics are suppressed
  in the agent. The locked Whisper dependency is `whisper-rs 0.15.1` with
  `whisper-rs-sys 0.14.1`; its callback closure setters leak allocations,
  so the inference path borrows hooks for the synchronous call.
- A capture holds one lifecycle activity guard from `Accepted` through
  cleanup, including native worker cancellation. The update gate reports
  `dictation` as an idle blocker. A forced drain cancels the stream and
  the inference worker. Dictation adds no chat or terminal event work and
  has no idle polling or resident inference thread. The service allocates
  one bounded audio vector and passes a slice to Whisper.
- Slice 2i is approved (O2 below). GPUI switch-over, microphone permission, the real launchd
  latency and contention measurements, and the final guards remain in
  their named slices. The mini can run the ignored transcript parity and
  RSS tests using `GITTERM_V6_STT_TEST_MODEL` set to a scratch model, with
  synthetic speech generated in memory.

Revision 3 answers the re-check of revision 2 (PROCEED WITH CHANGES) and the
coordinator's revision 3 decisions (§7, marked *decided*). It is re-pinned to
the **final** Stage 8 plan, `4f1c37e1` (revision 2 followed `f0751707`). The
changes:

- Preview: both Stage 8 compatibility spawns (P1 and P2) and both branches
  that choose them (no agent installed; a `Handshake` without
  `preview_agent_v1`) are deleted in slice 5. Preview below the floor shows
  Stage 8's read-only panel and offers no **Update agent** (§6.13).
- The GPUI single-instance lock is not a client file. What it guards today is
  written out in row W3; its jobs go to 1(b), Stage 4, Stage 6 and the agent
  (§2.12). The client also keeps its presentation outbox and startup retry
  marker (W15, W16).
- A Stage 9 client keeps sending the legacy read shape to an older remote
  host (row R1).
- G1 is an edge check on `gitterm-core` and `gitterm-browser`.
  `gitterm-browser` is inside the guard. A core-side scan pins every spawn,
  listen, watch and write site outside `agent-host` items, and §1.2's list of
  core wrappers is derived from it. G2 covers the async-std-family crates and
  `open`. G4 watches only watcher, listener, XPC and LaunchServices imports.
  G5 follows signed-image executions and their descendants by audit token, fails on dropped events and
  states its run time. The dictation scenario runs only in the release proof,
  on the mini. G1–G4 run in the local mini gate, because CI runs only after
  merge.
- Dictation: the window from `Accepted` to `Started` is defined. Microphone
  permission is read in process. Muted and virtual devices are handled, and
  the latency bar runs from the toggle to the first captured sample.

The source of record is "Stage 9 · Agent speech-to-text and final client
guard" in the agent-only master plan (`AGENT-ONLY-master-plan.md` at
`dcf7b315`), with its Principal model, Store handoff, Done checklist §1–5
and Release proof. This plan also builds on:

- the Stage 4 plan (`ff08f78a`), which imports `stt_enabled` (keeping field
  presence) and `stt_model_path` into the host settings snapshot and leaves
  STT consumption to this stage. Its local client floor (`stage4-floor.json`,
  "every handoff raises the local client floor") is the mechanism the
  Stage 9 floor uses;
- the final Stage 8 plan (`4f1c37e1`): `PrepareImage` (D8), agent
  turn-snapshot maintenance (M1, D10), `S/os_activation.rs` (D1, §3.3), the
  local-owner `PreviewAgent` stream (D11, §3.6) and the Preview
  compatibility spawn of exactly two argument vectors (P1, P2, §3.6), the
  two client files (`gpui.stderr.log`, D9; the Safe Mode marker, W7; §2.7),
  the recovery marker given to Stage 6 (W6), the legacy read shapes kept for
  older remote Macs (§2.2), and the `STAGE9-FLOOR` markers its guard counts
  (slice 6, `legacy_handlers_listed`);
- the Stage 5 (`bee9f193`), Stage 6 (`ea0c76ae`) and Stage 7 (`7a4009f5`)
  plans for the rows they own and the guards they add;
- the owner decisions IPHONE-DICTATION (keep Apple's on-phone recognizer as an
  input device), PI-CHATS (the final guard fails on any GPUI provider spawn),
  ICED-RETIRE-SCOPE (the agent keeps its embedded microphone string),
  AGENT-ONLY and AGENT-OWNS-ALL.

This plan does not restate those documents.

**Line references** are pinned to `9a312379`, the Stage 3 branch head. That
head contains 1(b) and 1(d). `S/` is `gpui/crates/shell/src/`, `CH/` is
`gpui/crates/chat/src/`, `T/` is `gpui/crates/terminal/src/`, `G/` is
`gpui/src/`, `C/` is `crates/gitterm-core/src/`, `A/` is `src/agentd/`,
`BIN/` is `src/bin/gitterm-agent/`. The build lands after Stages 4 and 8.

**Precondition check, slice 0.**

- Merge `origin/v6` into the Stage 9 branch. Never rebase (repo rule).
- Confirm on `v6`:
  - Stage 4: `HostSettings` serves `stt_enabled`; the local-owner path is
    the device-identity listener; the local client floor exists;
  - Stage 8: `Lifecycle.Watch` and `AgentHealth`, `S/os_activation.rs`
    within its §3.3 bounds, the local agent's `PreviewAgent` stream
    (`preview_agent_v1`), and the `STAGE9-FLOOR` markers on the Preview
    compatibility spawn (both vectors, P1 and P2, and both branches that
    choose it) and on the legacy `ReadFile`/`ListDir` handlers. Preview has
    no service label of its own: Stage 8 runs it as a child of the local
    agent. Record P2's literal argument vector as Stage 8 slice 0 wrote it
    (Stage 8 §3.6 allows it to differ from `["serve", "--addr",
    "127.0.0.1:0"]`);
  - the guards from Stages 1(b), 3, 4, 6, 7 and 8.
- Run the inventory test (slice 0, below) on the merged head. A row this plan
  assigns to an earlier stage that is still reachable fails the test; it is
  reported to the coordinator as that stage's gap. The final guard fails on
  it either way.

## 1. Inventory (done is measured against this list)

### 1.1 Desktop dictation today

| ID | Where | What it does today | Stage 9 destination |
|---|---|---|---|
| D1 | `S/dictation.rs:35-47` (`Engine`, `CoreEngine::start`; `:49` "CPAL requires stopping/dropping the stream on its starting thread"), `C/dictation.rs:118-189` (`Recorder::start`), `:191-225` (default input with a fallback to the first working device) | CPAL capture, started and stopped **on the UI thread**. Each callback downmixes into one growing `Arc<Mutex<Vec<f32>>>` at the device rate (about 192 kB/s at 48 kHz) | **Stays in the client**, on a dedicated capture thread that owns the stream (§2.4). Keeps device selection and fallback. Frames are streamed to the agent instead of buffered (§2.3) |
| D2 | `C/dictation.rs:35-56` (`downmix_f32`, `downmix_i16`), `:58-79` (`resample`, linear, whole buffer), `:17-33` (`audio_stats`, over the **device-rate** mono samples, f64 sum of squares), `:82-86` (`should_transcribe`: 0.25 s minimum, near-silence by RMS and peak), `:90-114` (`recording_diagnostics`) | Framing and the silence filter. Resampling runs inside `Transcriber::transcribe` on the inference thread | **Client.** Downmix stays in the cpal callback, as in v6. The resampler becomes incremental and runs on the capture thread, with output bitwise equal to `resample` (§2.3). Samples stay f32 on the wire (decided). Statistics become running sums over the same pre-resample samples, in the same order, so the filter needs no whole buffer |
| D3 | `S/dictation.rs:48-67` (`CoreEngine::stop`): model path `desktop_config_dir()/models/ggml-base.en.bin` (`:58-60`), then `Transcriber::load` and `transcribe` in one background job (`:62-65`) | GPUI loads the 148 MB model **on every utterance** and runs Whisper in-process on the GPUI background executor. `stt_model_path` is ignored | **Agent.** Removed from GPUI |
| D4 | `C/dictation.rs:240-308` (`Transcriber`): `load` (`:245-268`, missing-model text with a `curl` command `:246-254`); `transcribe` (`:270-307`, greedy, `language=en`, `no_speech_thold 0.6`, thread count left at whisper.cpp's default `min(4, hardware_concurrency)`) | Model load and inference | **Agent**, behind the new core feature `stt-inference`. Parameters are unchanged; the thread count is set explicitly to the same value (§3) |
| D5 | none | No install. A missing model surfaces only as the stderr `curl` hint (D4). There is no UI | Agent model status (§2.6), with an Install action (§7, O2) |
| D6 | `src/config_import.rs:55` (`("models", Plan::Copy)`) | The V5 first-launch import copied `models/` into the desktop root. That copy is the only model source on an upgraded Mac | One-time verified transfer into the agent root (§2.7). The source stays historical |
| D7 | `C/settings.rs:220,683-686,710-712` (`stt_enabled` defaults to true; `stt_model_path`); `S/lib.rs:887-888` (`Dictation::new(settings.stt_enabled)`, read once at startup) | Enable flag read once. Path never read | Agent reads both from the Stage 4 `HostSettings` snapshot. GPUI follows `stt_enabled` live through `HostSettings.Watch` (§6.18) |
| D8 | `S/dictation.rs:70-131` (`Origin`, `Phase`, `toggle`); `:134-152` (`dictation_origin`); `:236-257` (`dictation_target` rejects a closed, switched or replaced pane) | Destination binding by pane and view entity | **Client**, unchanged. A capture ID and a `Connecting` phase are added (§2.4) |
| D9 | `S/dictation.rs:193-235` (`finish_dictation`): chat `insert_dictation` (`CH/view.rs:588-596`, `CH/composer.rs:371`) with focus only if still active; terminal raw bytes (`C/dictation.rs:9-11`) unless `pty_blocked` | Insertion | **Client**, unchanged |
| D10 | `S/dictation.rs:173-190` (500 ms pulse calls `cx.notify()` on `Shell`); `:261-283` (indicator); `S/lib.rs:3945` (`mic:` in the workspace bar) | Each pulse re-renders the whole `Shell` view | A separate indicator entity. Pulse and progress notify only that entity (§3) |
| D11 | `S/dictation.rs:153-157` (Preview refuses dictation); `S/lib.rs:5244-5246` (`IcedStt` menu context); `:5428-5430` (`SttToggle`); `S/app_menus.rs:62,232-233,872` | Entry points | Unchanged, Preview refusal included (so a Preview bundle never opens the microphone; slice 0 uses a probe bundle, §2.5). Availability also follows agent status (§2.11) |
| D12 | `crates/gitterm-core/Cargo.toml:10,35-36` (`stt = [whisper-rs, cpal]`); `gpui/crates/shell/Cargo.toml:9`; `gpui/Cargo.toml:15`; `Cargo.toml:86-87` (root `default = ["stt"]`) | A single feature links both capture and inference into GPUI and into the root crate (Iced and the agent) | Split into `stt-capture` (cpal) and `stt-inference` (whisper-rs). GPUI gets capture only. The agent gets inference (slice 1). The root crate drops `cpal` once Iced stops compiling (G3) |
| D13 | `Info.plist:5-6`, embedded into both root binaries by `build.rs:19-28`; `scripts/bundle-gpui.sh:56-57`; `scripts/verify-gpui-bundle.sh:33`; `tests/gpui-bundle-scripts.sh:84,224` | Microphone usage strings | GPUI keeps its string because it captures. The agent keeps its embedded string (ICED-RETIRE-SCOPE) but never opens a microphone (G3) |
| D14 | `src/main.rs:2039-2043` (Iced model path), `:2061`, `:7558-7562` (Iced keeps a loaded `Transcriber`) | The retired Iced path | Not a shipped client after Stage 2. The guard checks it stays out of packaging (G5) |
| D15 | `crates/gitterm-mobile/src/voice.rs:17-27` (`VoiceInput::Transcript(String)`), `C/chat/voice.rs` | iOS hands-free mode receives **text** from the app's OS recognizer. There is no audio or model in this repo's mobile surface. The phone web UI has no speech code | Unchanged (IPHONE-DICTATION). Audit in G1 and G5 |
| D16 | `S/dictation.rs:27-29,223`, `C/dictation.rs:92-109` | `[STT]` failure text (start failure, model error, transcription error, terminal write failure, silence and short-recording notes) goes to stderr only | Shown in the indicator and its tooltip (§2.6, §6). Diagnostics stay in `gpui.stderr.log` |

### 1.2 Remaining client process, write, listener, thread and watcher sites

**Scan.** The production-only rule from `tests/workspace_catalog_guard.rs`
(it skips `#[cfg(test)]` items, `tests` and `*_tests` files), over
`gpui/src/` **and** `gpui/crates/`. A site counts when GPUI code calls a
spawn, write, listener, timer, thread, runtime or watcher API directly, **or
calls a core or browser function that does**.

**The wrapper list is derived, not hand-written.** The core-side scan
(§4, "Core-side scan") lists every spawn, listen, watch and write site in
`crates/gitterm-core/src` and `crates/gitterm-browser/src` that is not inside
an `agent-host` item, keyed by enclosing function, in the pinned
`gpui/ownership-guard/core-allowlist.toml`. The GPUI scan counts a call to
any function on that list, or to a function that reaches one, as a site. At
`9a312379` the list includes, beyond the obvious ones
(`git_status::git_command`, `attention_notifications::post_notification_script`,
`preview::WriterLease`, `gh_identity`, `editor::launch_command`,
`log_server`, `task_mcp`, `codex_exec`, `turn_snapshots`, `atomic_file`,
`merge_plan`): `remote::token::resolve_token_ref` (`C/remote/token.rs:81`,
`security find-generic-password`), `git_facts::{run_git_records, git_text}`,
`review::collect` (`C/review/collect.rs:180-194`, `git`),
`issues::fetch_round` (`C/issues.rs:599-610`, `linear`), and in
`gitterm-browser` the Chrome launch and CDP listeners
(`browser_control.rs`), the MCP child (`browser_mcp.rs`), the recording
spawn and listener (`browser_recording.rs`), the agent browser launch
(`agent_browser.rs`) and the profile writes. Slice 0 produces the full list
from the scan; the rows below name the GPUI call sites it finds.

Every row names an owner: an earlier stage plan (as Stage 8 revision 2 now
places it), **client-owned** (allowed, with the reason that goes into the
guard's table), or **Stage 9** with its slice.

**Processes**

| ID | Where | What | Owner |
|---|---|---|---|
| P1 | `G/macos.rs:27-28` | `/usr/bin/open -- <url>` on a thread for URL clicks in the terminal window | Stage 8 E4 (`cx.open_url`) |
| P2 | `S/agent_lifecycle.rs:148,170,202` | version probe, installer, `launchctl` | Stage 8 G4, G5 deleted; G6 becomes `S/os_activation.rs`: **client-owned**, `/bin/launchctl` `print`/`bootstrap`/`kickstart` only, within Stage 8 §3.3 |
| P3 | `S/chat/preview_agent.rs:129-173` (`bundled_agent`, `supervise`, `kill_on_drop`) | Preview's compatibility spawn after Stage 8 §3.6: **P1** `["serve", "--preview-claude", <root>, <cwd>, <uid>]` (Claude Preview chat) and **P2** `["serve", "--addr", "127.0.0.1:0"]` with only `GITTERM_V6_AGENT_CONFIG_DIR` set (Preview task agent, or the literal Stage 8 slice 0 recorded). Two branches choose it: **no agent installed** (§3.2 "Not installed"), and an agent whose `Handshake` lacks **`preview_agent_v1`** | Stage 8 D11 moves Preview's normal start to the local agent's `PreviewAgent`; both vectors and both branches carry `STAGE9-FLOOR` → **Stage 9 slice 5** deletes both spawns and both branches. In either case Preview then shows Stage 8's read-only panel and spawns nothing (decided, §6.13). Tests: `preview_without_agent_spawns_nothing`, `preview_with_pre_stage8_agent_spawns_nothing` |
| P4 | `S/git_view.rs:916-920` → `C/git_status.rs:11-12` (`git_command` = `Command::new("git")`) | git for worktrees, branches and status | Stage 7 G8–G11 |
| P5 | `S/notifications.rs:486` → `C/attention_notifications.rs:146-160` | `osascript -e 'display notification …'` on a thread, one process per notice | Stage 7 N1 and N12 (`UNUserNotificationCenter` in process, its D8) |
| P6 | `S/work_sidebar.rs:2448` → `C/gh_identity.rs:215-216` | `repository_slug_for` spawns **`git`** (not `gh`) to read the origin remote, inside the PR review checkout job | **Landed before Stage 9 slice 4b.** The agent verifies the watched branch and repository origin in its PR review action, then returns the checkout to GPUI |
| P7 | `S/task_host_runs.rs:875` | delegation guard `git` | 1(b) (Stage 8 E7) |
| P8 | `S/chat/provider.rs:295,738`, `S/workspace_navigation.rs:304-334`, `T/pty.rs:53-62` | app-hosted providers and PTYs | 1(a–d). `T/pty.rs` only under `test-local-pty` (`T/lib.rs:12-13`); G1 keeps that feature out of the shipped graph |
| P9 | `S/content/actions.rs:170-191` → `C/editor.rs:82-110` | **Open in editor** | Stage 8 E1 (`OpenInEditor`) |
| P10 | `CH/view/attachments.rs:84-91,226-262` | `/usr/bin/sips`, `/usr/bin/base64`, scratch files | Stage 8 W3, D8 (`PrepareImage` keeps `sips`; decided) |
| P11 | `S/chat/external.rs:10-45` | 5 s process-tree observation of a local chat's PID (`codex_exec::Libproc`, `runtime.local_pid()`) for codex-exec runs | **Landed before Stage 9 slice 4b.** The Claude registry runs the external-run observer on the agent. GPUI receives the run cards from the chat stream |
| P12 | `S/remote_client.rs:321` (`PreviewSourceHost::backend` passes `remote::token::resolve_token_ref`) → `C/remote/token.rs:81` | `/usr/bin/security find-generic-password … -w` for a `keychain:` token ref when a remote backend connects | Stage 4 slice 3 (handoff N: "`resolve_token_ref` reachable only from agent code"; the relay resolves credentials). Slice 0 confirms no GPUI path reaches it |
| P13 | `S/data.rs:1229,1604,1656` (`WorkGit` → `git_facts::run_git_records`, `git_text`) | `git worktree list` and other git reads while building the Work overview | Stage 7 G14 (Work overview from the agent) |
| P14 | `gpui/crates/review/src/repo.rs:100` → `C/review/collect.rs:180-194` (`load_review_source`) | `git` for the review source | Stage 7 `Repo.Review` (Stage 8 §1.7 confirms the snapshot reads go there too) |
| P15 | `S/work_background.rs:306` → `C/issues.rs:599-610,643,683` (`fetch_round` → `run_linear`) | `linear` CLI for issue titles | Stage 4 T2 (issue poller, handoff K) |

**Writes**

| ID | Where | What | Owner |
|---|---|---|---|
| W1 | `G/stderr_log.rs:36-81` (`create_dir_all`, `remove_file` and `rename` for rotation, append open 0600, `set_permissions`) | GPUI's own `gpui.stderr.log` | **Client-owned** (Stage 8 W4, D9) |
| W2 | `S/safe_mode.rs:33-56` | Safe Mode launch marker `startup-launch` | **Client-owned** (Stage 8 W7) |
| W3 | `S/lifetime.rs:73-84` (`Lifetime::acquire`: `Preview::create_private_dir` on the GPUI root, then core `StateLock::acquire` of `.task-host.lock` there; `hold_source` takes the same lock on the desktop root, called from `S/lib.rs:6550`) | GPUI lifetime lock. **What it prevents today** (read at `9a312379`): (a) a second GPUI on the same GPUI root, which fails with `LockError::Busy` "GitTerm state root is already in use" (Live and Preview have different roots and run side by side, `S/task_host_tests.rs:593`); (b) the Stage 4 GPUI root fence: the requester's held lease stops another GPUI writing that root while the agent reads it for `ActivateDesktopState` (Stage 4 §2.2); (c) the recovery-marker check runs under it (W4); (d) on the desktop root, Iced and GPUI Live exclude each other, and the lease is passed to the desktop store (`S/lib.rs:6552`), the connect form's writer (`S/connect_form.rs:27,62`) and the task host (`TaskHostOwner::start_locked`, `S/lib.rs:6707`); the agent's Iced probe reads its holders (`src/iced_retirement.rs:187-215`) | **Not client-owned, and not a client file** (decided: Stage 8 allows two). It guards more than task hosting, so it is split: (d) goes with 1(b) (task host, Stage 8 W8/W9), Stage 4 I11 (desktop store) and Stage 4 slice 3 (connect form); the Stage 3 plan already says a current GPUI takes neither source lock. (c) goes with W4 to Stage 6. (b) and (a) move to the agent in **Stage 9 slice 5** (§2.12): the agent takes the GPUI root lock itself for `ActivateDesktopState`, and it refuses a second local-owner GPUI session. Slice 5 deletes `Lifetime::acquire`'s directory creation and lock |
| W4 | `S/lifetime.rs:143-196` | recovery marker `.gpui-shutdown-pending` | Stage 6 (Stage 8 W6). **Not an exception** (decided) |
| W5 | `S/preview.rs:138-145` (writer thread) → `C/preview.rs:400` (`WriterLease::replace_layout`) | Preview layout writer | Stage 4 I11 (no layout writer in GPUI) |
| W6 | `S/chat/lease.rs:18-28` (used by `S/chat/provider.rs:242`) | Preview provider `.writer` lease | 1(a), with the GPUI provider |
| W7 | `S/task_host.rs:309-326,2406`; `S/task_host_launch.rs:2440-2485` | task seed copy, instance directory, brief docs | 1(b) (Stage 8 W8, W9) and Stage 5 |
| W8 | `S/view_preferences.rs:25`, `S/lib.rs:2090`, `S/chat/controls.rs:237`, `S/live.rs:25-26`, `S/work_background.rs:402-404`, `S/content/session.rs:563-574` | settings, `live-source.json`, Work focus, viewed marks | Stage 4 (S, I, W rows; Stage 8 W5) |
| W9 | `S/pr_live.rs:929-933`, `S/task_host_mirror.rs:994` | merge plan writes | Stage 6 |
| W10 | `S/content/actions.rs:94-123,225-267` | **Open in browser** temporary HTML | Stage 8 W1, W2 |
| W11 | `S/sessions.rs:3210-3226` | **Recreate directory & resume** runs `create_dir_all` on the recorded cwd | **Landed before Stage 9 slice 4a.** GPUI calls owner-only `Find.RecreateDirectory` with a qualified conversation ID and expected recorded cwd, then resumes on success |
| W12 | `S/workspace_config.rs:2386-2389,2420-2445` | `save_live_workspace_for` removes a folder created for an unsaved workspace | Stage 3 residue. Slice 0 checks reachability; if reachable it is a Stage 3 gap |
| W13 | `S/chat/resume.rs:330-363` → `S/chat.rs:2406-2414` | `ShutdownCommand::Persist` waits on a `DesktopStore` receipt on an `IngressPoll` loop | Stage 3 (catalog tab writes) and Stage 4 I11 (desktop store drain). The wait goes with the write |
| W14 | `S/remote_shell.rs:1616-1626` | 1.5 s debounce, then `save_remote_tabs_on_quit` | Stage 3/4 I10 (tab edits through the catalog). Slice 0 confirms it is a catalog request. The one-shot debounce is presentation (row T5) |
| W15 | `S/stage4_live.rs` → `C/stage4_outbox.rs` | Presentation outbox | **Client-owned.** Persist pending device presentation changes if the owner is offline at quit. Replay on the next connection and remove only after acknowledgement. |
| W16 | `S/startup_retry.rs` (`configure_from`, `mark_restart`) | Startup retry marker | **Client-owned.** The successful automatic retry creates a per-chain marker in the user temp directory. The relaunch consumes it so the same restart chain can only retry once. |

**Listeners**

| ID | Where | What | Owner |
|---|---|---|---|
| L1 | `S/task_host.rs:836-846` | log server (`log_server::start_server`, `start_server_on`) | Stage 8 L1 |
| L2 | `S/task_host.rs:787,809` | task and browser MCP backends | 1(b), Stage 6 slice 7 (Stage 8 L5) |
| L3 | `S/task_host_mirror.rs:505,609` (`task_mcp::prepare_on`, `browser_mcp::prepare_scoped`) | mirror re-hosting, `cfg(test)` today | 1(b), Stage 6 slice 7 (Stage 8 L6). The guard fails if either leaves `cfg(test)` |

**Protocol compatibility kept (decided)**

| ID | Where | What | Owner |
|---|---|---|---|
| R1 | the Stage 8 content client (Stage 8 §2.2: the `workspace_uid` shape to hosts with `content_v1`, the legacy `ReadFile`/`ListDir` shape to remote hosts without it) | A Stage 9 client still **sends** the legacy read shape to a remote host whose agent lacks `content_v1`. The remote agent does the read, so no client reads a file | **Client-owned protocol compatibility**, kept as v6 behaves. Slice 5 deletes only the agent's legacy **handlers** (no Stage 9 agent serves the legacy shape); the client's sender for older remote hosts stays. Test: `legacy_shape_sent_only_to_remote_without_content_v1` (a fixture remote without `content_v1` receives the legacy shape and the client opens no file; a local or `content_v1` host never receives it) |

**Loops, timers and threads that do background work**

| ID | Where | What | Owner |
|---|---|---|---|
| B1 | `S/lib.rs:944-975` (5 s, `chrome_cache::AGE_INTERVAL`) | one tick that calls: worktree presence, `chrome.tick` (waiting-age labels), chats overview, task rail worktrees, PR auto-tell, shown issue titles, git visibility and Git sidebar worktrees, Work overview | Per call: worktree presence and task rail Stage 7 G9; chats overview Stage 7 `Find.WatchOverview`; PR auto-tell Stage 6 P6; issue titles Stage 4 T2; git visibility and worktrees Stage 7 G8; Work overview Stage 7 G14. `chrome.tick` is presentation (T6). After those stages the tick is the waiting-age clock only |
| B2 | `S/lib.rs:994-1011` (15 s) | `refresh_repo_snapshot_in_background`, `refresh_saved_facts` | Stage 7 (G1 clock deleted; M6 saved facts) |
| B3 | `S/lib.rs:4784-4803` (2 s) | run-tab URL poll: while any bottom run tab has no detected URL, notifies the whole `Shell` every 2 s | **Landed before Stage 9 slice 4b.** The PTY output event delivers the URL; the bottom panel notifies only when the visible selected run tab gains its URL |
| B4 | `S/pr_live.rs:232-289` (5 s worker jobs, publish refresh) | PR watch loops | `cfg(test)` fixture only at this pin (`:231`); production PR state comes through the Stage 6 mirror (P5). The guard fails if they leave `cfg(test)` |
| B5 | `S/work_background.rs:86-110` (5 s) | Work notes jobs | Stage 4 W2 |
| B6 | `S/task_host.rs:1093-1125` (delivery poll, 250 ms worker tick) | GPUI task host | 1(b), Stage 6 D5 |
| B7 | `S/task_host_agent.rs:102-212` (100 ms catalog wait, 15 s ready deadline, `IngressPoll`, 1–30 s backoff) | the GPUI task host's link to the agent | 1(b), Stage 6 B6 |
| B8 | `S/task_host_mirror.rs:133-148,196-402,447-475` | mirror `IngressPoll` loops | Stage 7 M7, M8 |
| B9 | `S/view_preferences.rs:264-272` (15 s) | terminal log export | Stage 8 L3 |
| B10 | `S/agent_lifecycle.rs:376-445` (5 s, `:434`) | lifecycle probe loop | Stage 8 G2 |
| B11 | `S/chat/background.rs:119-130,200-212` | turn-snapshot sweep | Stage 8 M1 (decided) |
| B12 | `S/browser.rs::start_browser_poll` (1 s) | managed browser status, telemetry and workspace labels, with no visibility gate | Stage 9 slice 5. Push browser revisions on the owning TaskHostLink. See the approved design below. |
| B13 | `S/remote_catalog.rs:208,252` (thread, 3 s), `S/notifications.rs:474-490` (200 ms), `S/owner.rs`, `S/remote_shell.rs`, `S/remote_workspaces.rs` | remote and attention timers | Stage 7 (N, M and G rows, mirror guard) |
| B14 | `S/dictation.rs:173-190` | dictation pulse | **Stage 9 slice 3** (indicator entity) |

**Presentation and client runtime timers and threads** (client-owned; each
is a row of the guard's allowlist with this reason)

| ID | Where | Reason |
|---|---|---|
| T1 | `CH/view/transcript.rs:321-330` | 900 ms one-shot row flash |
| T2 | `S/content/window.rs:160-170` | 30 ms cover sync while a content window has entries (returns at once when empty). Slice 0 records whether it renders when nothing moved; if it does, that is an R4 finding for the coordinator |
| T3 | `S/lifetime.rs:285-296` | 200 ms poll of `shutdown::signal_requested` so SIGTERM quits through the barrier. No render |
| T4 | `S/safe_mode.rs:64-71` | one-shot 60 s clear of the Safe Mode marker (W2) |
| T5 | `S/remote_shell.rs:1620-1626` | one-shot 1.5 s debounce per cwd change (W14) |
| T6 | `S/chrome_cache.rs:27` (`chrome.tick`), Stage 7 N10 attention pulse, `CH/copy.rs` copy feedback, `CH/view.rs` and `CH/view/visual.rs` animation, `S/task_panel.rs:3213,3269,3364` UI yields, the Stage 9 indicator pulse | presentation clocks |
| T7 | `S/local_agent.rs:376-394,466-472,483-500` (threads with `tokio::time::timeout`), `T/session.rs:144,230`, `T/services.rs:118`, Stage 8 `AgentHealth` reconnect backoff, `S/os_activation.rs` 5 s timeout, the Stage 9 dictation stream and capture thread | client transport to the agent |
| T8 | `S/lifetime.rs:38` (quit drain thread), `S/chat.rs` `RuntimeShutdown` thread (`:2317-2320`) | client lifetime. `RuntimeShutdown` keeps only handle drops once M1 (Stage 8) and W13 leave it; slice 0 confirms |
| T9 | `tokio::runtime::Builder` in `S/` (`data.rs`, `local_agent.rs`, `remote_client.rs`, `remote_catalog.rs`, `live_catalog_startup.rs`, `content/interactions.rs`, `chat/navigation.rs` and others), `T/agent.rs`, `gpui/crates/review/src/view.rs`, `view/aggregate.rs` | a builder inside a file whose row is above goes with that row; the rest are client transport runtimes. Slice 0's inventory pins each site |

**File watchers.** GPUI has none today: no `notify`, `FSEventStreamCreate`
or `kqueue` in `G/` or `gpui/crates` production code. The only watcher is the
agent's `C/find_watch.rs` (Stage 7 F3). But GPUI enables core `runtime`,
which pulls `notify` (`crates/gitterm-core/Cargo.toml:11`), so nothing stops
a GPUI watcher today. `notify` also reaches the GPUI graph through
`gpui-component`, and `axum` through `tonic` and `gitterm-browser`, so the
crates' presence in the graph proves nothing. Slice 5 moves `notify` and
`find_watch` behind core's `agent-host`. G1 then checks that `gitterm-core`
and `gitterm-browser` have no edge to `notify`, `warp` or `axum` in the GPUI
graph; G2 and the core-side scan check calls; G4 checks the linked binary
for `FSEventStreamCreate`.

Checked against Done checklist §1–5: every row of §1 (process hosting), §3
(writes), §4 (background) and §5 (creation) maps to an earlier stage, a
client-owned row, or a Stage 9 slice above. The §2 switches are removed by
their stages. This stage adds the STT row of §1 and the dictation part of
"Feature and behavior settings".

### B12 approved browser cutover

Fable reviewed this plan and the coordinator approved it for slice 5b.
The agent sends a browser revision on the existing owner TaskHostLink when
telemetry or browser status changes and once when the stream becomes Ready.
The connection opts into the additive event so earlier clients can keep
decoding the stream. The agent waits for its managed Chrome child's process
exit. For Chrome adopted after an agent restart, it holds a browser-level
DevTools WebSocket for the life of the browser host and reconnects once per
close. Both watches wait for events without a response deadline.

GPUI fetches a display snapshot on a revision while its window is visible,
with one in flight and a trailing fetch if the revision advances. Hidden
revisions only dirty the view. Showing a dirty window and completing an
action each trigger a fetch. Results belong to the link that requested them. Slice 5C removes the
older local agent fallback under the review below.

The task-pane and terminal lifecycle events publish the current labels and
local callers on change and once per Ready link, including while hidden.
An admitted local managed terminal registers before its startup command
can call the browser. The launch grant follows that agent PTY reservation
for up to 30 seconds, or until the app adopts it with the same generation.
The grant survives a publication that predates the launch. Replacement
links reject stale generations. Remote terminals are excluded from browser
grants. A failed publication is retried on the next browser revision,
window show or Ready link, using the previously collected labels.

Availability and the Safe Mode guard follow the owner link. A changed
projection redraws only the browser bar, keeping the other bar inputs.
Evidence redraws within its own view and counts seconds only while open and
visible. A visible completion or failure hint gets one expiry deadline.
The old five-second Shell repaint is removed. Browser revisions do not
walk panes or chat history. Publishing a changed title or terminal
membership examines panes at the task synchronization point, and a
reconnect performs one full publication. At 70 panes and 10,000 chat events,
a browser revision therefore reads no history or pane inventory.

Acceptance checks measure browser requests, app timer registrations and
wakes, label walks, Shell, bar, evidence and pane renders and task-pane
syncs. The 70-pane fixture covers 60 idle seconds stopped and running,
20 hidden revisions and one refresh on show, visible operations, Chrome
exit, hidden title and terminal closure, reconnect replay and immediate
first-terminal admission. The approved target is zero counts while idle
or hidden, one request and one bar render on show, at most two requests
for a visible operation with only the bar redrawn, and stopped status
within two seconds of an external exit. Hidden title changes and terminal
closure each publish once. A replaced link replays once and admits terminal
calls. The fixture also counts direct Shell notifications alongside raw
render entries to expose work from the existing five-second spine clock.

## 2. The STT contract

### 2.1 Transport and admission

- **Endpoint.** GPUI always dictates to the **local** agent over the existing
  authenticated loopback link (`S/local_agent.rs`, on the Stage 4
  device-identity listener). This holds when the destination pane belongs to
  a remote workspace: the audio goes to the local agent, and the client
  inserts the text into the remote pane's composer or PTY through the existing
  remote transport. No audio is sent to a remote agent.
- **Principal.** `Dictation` admits only the local-owner principal, derived
  exactly like `DesktopPrincipal::LocalOwner` (`A/workspace_catalog/rpc.rs:234-246`:
  a loopback peer carrying the host's own token). The desktop shared bearer, on
  loopback or remotely, gets `PermissionDenied`. A phone pairing gets
  `PermissionDenied`, and the phone bridge never routes to this service. The
  service is not added to the shared-bearer interceptor's tool set
  (`A/server.rs:3216-3227`).
- **Capability.** `dictation_v1` appears in `HandshakeResponse.capabilities`
  (`A/server.rs:1027-1077`) only on a local-owner handshake. Clients send
  `gitterm-dictation: v1`, following the catalog `REQUEST_CAPABILITY` pattern.
  An agent without the capability makes the client show **Update agent**.

### 2.2 Service

This is an additive `service Dictation` in `proto/gitterm/agent/v6/agent.proto`.
No existing field, number or RPC changes.

| RPC | Messages |
|---|---|
| `Status(DictationStatusRequest) → DictationStatus` | `{revision, state, detail, model{file_name, sha256, bytes}, limits{sample_rate=16000, channels=1, encoding=F32_LE, max_frame_bytes, max_duration_ms}, install{received, total}?}`. `state` ∈ `READY`, `ACTIVE` (a capture is in progress), `DISABLED` (`stt_enabled` false), `MODEL_MISSING`, `MODEL_INCOMPATIBLE`, `PREPARING` (transfer, install or verification in progress) |
| `WatchStatus(DictationStatusRequest) → stream DictationStatus` | A snapshot, then one event per state, model or limit change. `install` progress is coalesced to 1 % steps |
| `Dictate(stream DictationClientMessage) → stream DictationServerMessage` | Client messages: `Start{capture_id, encoding, sample_rate, channels, language}`, `Started{}` (the microphone delivered its first callback), `Audio{seq, data}`, `Finish{samples}`, `Cancel{}`. Server messages: `Accepted{capture_id, limits}`, `Progress{phase: RECEIVING / TRANSCRIBING, received_ms, percent}`, `Result{capture_id, text}`, `Failed{code, message}` |
| `InstallModel{request_id}` → receipt; `CancelInstall{request_id}` | Local owner only. The status watch carries the download size, progress and retry message |

Rules:

- The first client message must be `Start`, within 2 s, or the stream ends
  with `InvalidArgument`. `Accepted` is sent only if the state is `READY`.
  Otherwise the reply is
  `Failed{DISABLED / MODEL_MISSING / MODEL_INCOMPATIBLE / PREPARING / ALREADY_ACTIVE}`
  and the stream closes. **The client opens the microphone only after
  `Accepted`**, so an unavailable, busy or incompatible agent never starts a
  capture.
- **Concurrency 1 per host (decided).** One capture at a time, from `Start`
  until its `Result`, `Failed` or cancel. A `Start` while one is active gets
  `ALREADY_ACTIVE` before the microphone opens. There is no queue.
- `capture_id` is a client UUID. Results are not durable. A capture whose
  stream is gone releases its agent buffer and result. The client can replay
  its in-memory take on a new stream with a fresh capture ID (§2.11).
- **Opening the microphone.** After `Accepted` the client opens the device
  (§2.4). It sends `Started{}` when the first cpal callback has delivered
  samples, or `Cancel` if the open failed or the user aborted. The agent
  waits up to 10 s (`OPEN_TIMEOUT`, long enough for a Bluetooth headset that
  switches profile) and otherwise fails the capture with `MIC_TIMEOUT`.
  `Audio` before `Started` is `INVALID_AUDIO`. The 3 s `STALLED` clock starts
  at `Started`, which lets a slow device open before the stall clock runs.
- `seq` must increase by exactly 1. `data` must have a length that is a
  multiple of 4 and no larger than `max_frame_bytes`. A violation fails the
  capture with `INVALID_AUDIO`.

### 2.3 Audio framing and limits

- **Where each step runs.** cpal calls its data callback on CoreAudio's
  I/O thread, not on the capture thread that built the stream.
  1. **cpal callback (CoreAudio I/O thread):** downmix to mono f32 at the
     device rate (`downmix_f32` / `downmix_i16`, as v6 does in its callback)
     and `try_send` the chunk into a bounded device channel holding 2 s at
     the device rate. It never blocks and takes no lock (v6 locks a `Mutex`
     here). A device error or local callback overrun finishes the take with
     the audio already captured.
  2. **Capture thread (`gpui-dictation-capture`, §2.4):** receives chunks;
     updates the running statistics on these **pre-resample** device-rate
     samples, in order, with v6's f64 sum of squares (so `should_transcribe`
     gives v6's answer); resamples incrementally to 16 kHz and appends the
     samples to a take that grows as audio arrives.
  3. **RPC sender (agent transport runtime):** reads the take by offset,
     writing 100 ms frames (1,600 f32 samples, 6,400 bytes, little-endian)
     and a final partial frame when needed. A slow agent can delay the
     sender while device capture continues.
- **Wire format (decided).** Mono, 16 kHz, **f32**: 64 kB per captured
  second over loopback. The samples Whisper receives are bit-for-bit the ones
  v6 passed to `state.full` (the incremental resampler is bitwise equal to
  `resample`), so transcripts can match v6 exactly. `max_frame_bytes` =
  32,000 (0.5 s).
- **Duration.** `max_duration_ms` = 600,000 (38.4 MB of f32; O3). The client
  stops capture at the limit and sends `Finish`. The agent refuses bytes past
  the limit with `TOO_LONG`. v6 has no limit (§6).
- **Silence filter.** At stop the client applies `should_transcribe` to its
  running statistics (pre-resample, as above), with the exact v6 thresholds
  (`C/dictation.rs:13-15`).
  A recording that fails the filter sends `Cancel`, not `Finish`, so the agent
  never runs inference on it. `recording_diagnostics` keeps its text, in
  `gpui.stderr.log`; the indicator shows the short reason (§2.5).
- **Transient audio.** The agent holds frames in one `Vec<f32>` per capture,
  in memory, and passes it to Whisper without a copy. Audio is never written
  to disk, logs, transcripts or receipts. Agent logs record
  `capture_id`, duration, byte count, phase timings and outcome only, never
  audio bytes and never the transcript text.

### 2.4 Client phases, from toggle to insertion

`Phase` (D8) gains `Connecting{capture_id, origin, step}` between `Idle` and
`Recording`. The origin is bound at the toggle, as v6 binds it at start.
`step` is **AwaitingAccess** (only when the microphone authorization is not
determined: from the toggle until macOS answers its prompt, §2.5; no stream
is open yet), **AwaitingAccept** (from `Start` until `Accepted`) or
**OpeningMic** (from `Accepted` until the capture thread reports `Started`,
which is the first cpal callback). `Recording` begins at `Started`.
AwaitingAccess follows the AwaitingAccept column below, except that no
stream exists, so nothing is sent to the agent.

**Indicator in Connecting.** The mic item shows a dim, non-pulsing glyph with
"Starting…" (tooltip: "Connecting to the agent" in AwaitingAccept, "Opening
‹device›" in OpeningMic). It turns into v6's recording state only at
`Started`, so the user is not invited to speak before audio is captured.
AwaitingAccess shows "Waiting for microphone access".

| Event | Connecting · AwaitingAccept | Connecting · OpeningMic | Recording | Transcribing |
|---|---|---|---|---|
| Toggle (shortcut or menu) | Abort: close the stream (sending `Cancel` if `Start` was sent), back to `Idle`. No microphone opened | Abort: tell the capture thread `Stop` (it drops the stream, or abandons the open when it returns), send `Cancel`, back to `Idle`. Nothing is sent as audio | Stop: `Finish` or, below the silence filter, `Cancel` (v6 semantics) | Ignored while transcribing (v6) |
| Focus moves to another pane or view | Nothing; the origin stays bound | Nothing | Nothing (v6) | Nothing (v6) |
| Origin pane closed, switched or replaced | Abort as the toggle. When `Accepted` arrives the client re-checks `dictation_target` and sends `Cancel` instead of opening the microphone | Abort as the toggle | Stop capture, `Cancel`, discard (§6.19; v6 kept recording) | `Cancel`; the agent aborts Whisper (§2.5) |
| Client timeout | No `Accepted` within 2 s of `Start`: close the stream; "Agent didn't answer · retry" | No `Started` within 10 s of `Accepted` (the agent's `OPEN_TIMEOUT` applies too): `Stop`, `Cancel`; "Microphone didn't start · retry" | — | Result timeout (§2.5) |
| `Failed{…}` | Show the reason (§2.11), `Idle` | `Stop`, show the reason | Retain audio and keep capturing; recover the stream as in §2.11 | Retain audio and show the reason or retry as in §2.11 |
| Link lost | As the timeout | Once the device opens, keep its audio and recover the stream | §2.11 | §2.11 |
| Quit (`lifetime::quit`) | Close the stream | `Stop`, `Cancel` | `Stop`, `Cancel`; the recording is discarded, never transcribed or inserted | `Cancel`; the agent aborts Whisper. Quit does not wait for a result |

The origin-closed rule is event-driven: the dictation state observes the
release of the origin view entity (`cx.observe_release`) and the pane's
replace and switch events that `dictation_target` already checks. Nothing
polls. **Quit** registers a `dictation` drain on the lifetime barrier
(`S/lifetime.rs`, `Barrier::register`): it sends `Stop`, waits at most 1 s
for the capture thread's `Ended` (the thread drops the stream itself), and
sends `Cancel` if the stream is still open. It never delays quit beyond that
second.

**Where cpal runs.** v6 starts and stops the cpal stream on the UI thread
(D1), because a stream must be stopped and dropped on the thread that started
it. Stage 9 gives each capture one named thread (`gpui-dictation-capture`,
`std::thread::Builder`) that builds, plays, stops and drops the stream. The
UI thread sends it `Open` and `Stop` and receives `Started`, `Failed` or
`Ended`. The device open, which can block (and which shows the permission
prompt in §2.5's fallback), then never blocks the UI thread. The thread exists only while a
capture runs. It is a T7 allowlist row.

**Insertion binding.** `Result` carries `capture_id`. The client inserts only
if the phase is still `Transcribing` with that ID and `dictation_target` still
matches (D8). A duplicate or late result is dropped. Insertion keeps v6
semantics (D9). Submission still needs its own action.

### 2.5 Microphone permission, progress and cancel

**Permission (macOS TCC).** GPUI holds the microphone permission (D13).

- **The status is read in process.** At the toggle, GPUI reads
  `AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio` through
  `objc2` (`class!` and `msg_send!`, linking AVFoundation; `objc2` is already
  in `gpui/Cargo.lock`, so no crate is added). It is a fast in-process call:
  no spawn, no file, no wait. The status chooses the path and the text:
  - **Authorized:** `Start` at once.
  - **Denied or Restricted:** no stream, no device open. The indicator
    shows "Microphone access is off for GitTerm" with **Open settings**
    (`cx.open_url` on the System Settings › Privacy & Security ›
    Microphone pane). v6 opened the device, recorded silence and printed only
    the stderr note at `C/dictation.rs:109`.
  - **Not determined:** phase AwaitingAccess. GPUI calls
    `requestAccessForMediaType:completionHandler:`, which shows the macOS
    prompt, and the indicator shows "Waiting for microphone access". No
    `Dictate` stream is open, so no agent capture slot is held and no agent
    clock runs during the prompt. A grant moves on to `Start`; a refusal
    shows the denied text. A toggle while the prompt is up returns to `Idle`;
    macOS keeps the answer for next time.
- **Zero detection is only a fallback.** If the status read fails (class
  missing, unknown value), or the status is Authorized and every sample is
  exactly 0.0 for more than 1 s after `Started`, the indicator shows "No
  sound from ‹device› · it may be muted, or a virtual device with nothing
  playing into it" with **Open Sound settings**. This covers a hardware-muted
  input, a virtual device (a loopback or meeting-app device) with no source,
  and an unreadable status. When the status could not be read, the text adds
  "or microphone access is off". At stop such a recording fails the silence
  filter and gets `Cancel` with the same reason. Frames still flow, so
  `STALLED` does not fire.
- **No assumption about sample values.** A denied, a muted and a virtual
  device can all deliver exact zeros, and a quiet allowed one can deliver
  near-silence. The status read, not the samples, tells denial apart.
  Near-silence that is not exact zero gets v6's "Nothing heard" reason.
- **cpal open failure** (no device, device busy): the capture thread reports
  `Failed`; the client sends `Cancel`; the indicator shows "Microphone
  unavailable".

**Slice 0 check, on the gate machine (the mini), never the laptop.** Preview
refuses dictation (`S/dictation.rs:153-157`), so a Preview bundle never opens
the microphone and cannot be used. Slice 0 builds a **probe bundle**: a
minimal signed app with its own bundle identifier
(`com.cree8.gitterm.mic-probe`), GPUI's `NSMicrophoneUsageDescription`, the
slice 1 `stt-capture` code and the status read and request, run with an
isolated `HOME`. `tccutil reset Microphone com.cree8.gitterm.mic-probe`
resets only that identifier. Input is the loopback device slice 0 names for
G5. For not determined, denied (one owner click on **Don't Allow** on the
mini) and authorized it records: the status value, whether the request
shows the prompt, and, for a forced device open, whether frames flow and
whether they are exactly 0.0.

- **If slice 0 disproves the assumption** that the status read reflects this
  bundle's TCC state (for example it reports Authorized while frames are
  exact zeros after a denial): dictation stays correct, because silence is
  never sent to Whisper (the filter cancels it). Only the text is less
  precise: the zero-detection fallback shows its "or microphone access is
  off" form for every exact-zero recording. Slice 0 reports this to the
  coordinator, and §6.8 is reworded before slice 3 ships. If the request
  call shows no prompt, slice 3 opens the device directly (which shows the
  prompt) and treats exact zeros during OpeningMic as "Waiting for
  microphone access".

**Progress.** `Progress{RECEIVING}` is sent at most once per second of
received audio during capture. `TRANSCRIBING{percent}` comes from
whisper-rs 0.15.1's `FullParams::set_progress_callback_safe` (present in the locked crate,
`whisper_params.rs:571`), sent in 10 % steps only.

**Cancel.** A client `Cancel`, a dropped stream or a closed destination has
two cases:

- **receiving:** the buffer is freed;
- **transcribing:** an abort flag is set and checked by
  `set_abort_callback_safe` (`whisper_params.rs:617`), so Whisper stops
  within one decoder step and the result is discarded. The test counts
  abort-callback hits.

**Stalls.** The agent's 3 s clock starts at `Started` (§2.2). From then,
no `Audio` for 3 s fails the capture with `STALLED`: the callback stopped
(device removed) or the link stalled. A device that is slow to open is
covered by `OPEN_TIMEOUT` instead, and a muted device still sends frames.
The client allows 20 s plus half the recording's duration (320 s at ten
minutes) without send progress during the final flush and for a result
after sending `Finish`. A timeout triggers the retry policy in §2.11.

### 2.6 Model status

The agent computes status off the async runtime at service start, and again
on a settings change, a transfer, an install or a load failure. **No trial
load runs at service start (decided).** A model is trial-loaded only when it
is transferred, installed or adopted (§2.7); afterwards its receipt is
trusted.

- `DISABLED` if `stt_enabled` is false.
- `READY` if `<agent root>/models/ggml-base.en.bin` exists and its size and
  mtime equal the receipt's. Nothing is hashed or loaded.
- `PREPARING` while a transfer, install or adoption runs.
- `MODEL_MISSING` if the model is absent and no transfer source exists.
  `detail` names the agent-root path. The client offers **Install speech model**.
- `MODEL_INCOMPATIBLE` if a transfer, install or adoption failed the format
  check or the trial load. `detail` gives the reason, such as a bad magic
  number, unexpected hyper-parameters or a whisper load error.
- A per-request load failure moves the status to `MODEL_INCOMPATIBLE` and
  fails that capture with the same code.

The client shows these states, and every former `[STT]` stderr message
(D16), in the mic indicator and its tooltip (§6).

### 2.7 One-time model transfer

This follows the master plan's Store handoff: one move per store, staged and
atomically activated, with the source kept historical.

1. **When.** At agent start, if `<agent root>/models/stt-model-receipt.json`
   does not exist. It runs on a blocking thread, with status `PREPARING`.
2. **Source.** `<desktop root>/models/ggml-base.en.bin`. The desktop root is
   Stage 3's `activation.source`, normally `~/.config/gitterm-v6`. That is the
   path both GPUI (D3) and Iced (D14) read. `stt_model_path` is ignored, as in
   v6 (O4).
3. **Verify the artifact.** Use `lstat`: a regular file, not a symlink or
   hard-linked alias (`nlink == 1`), owned by the agent's user, size between
   10 MB and 4 GB. Then compute and record its SHA-256.
4. **Verify the format.** Check the ggml magic number and the hyper-parameter
   header (vocabulary and audio-state sizes consistent with a Whisper model),
   then trial-load the staged copy with `WhisperContext::new_with_params`.
   Recommended (O5): accept any model that passes the format check and trial
   load. A user who placed another Whisper model at the v6 path keeps it.
   The digest is recorded, and labelled when it matches the known
   `ggml-base.en.bin` digest. Slice 0 pins that digest from the upstream
   published value and confirms it on the gate machine. It is not guessed.
5. **Copy.** Stage into `models/.staging-<uuid>` (0600), `fsync`, re-hash the
   copy, rename it into place, `fsync` the directory, then atomically write
   the receipt `{origin: transfer, source, source_size, source_mtime, sha256, size, mtime, format, agent_version, at}`.
   An interruption leaves the destination inactive, and the next start
   resumes from the same staging name.
6. **Afterwards.** The source is never read again, including when the agent
   copy is later deleted. That case is `MODEL_MISSING`. Re-acquiring a model
   uses Install (O2) or a file the owner places at the agent path. It is never
   a second import.
7. **Adoption.** A model file at the agent path whose size or mtime does not
   match the receipt (the owner placed or replaced it) counts as an install
   (decided, C6). It is a one-time copy: the file is copied into the staging
   name, steps 3–5 run on the staged copy (so the file cannot change between
   check and use), and the copy is renamed over the placed file with a new
   receipt, `origin: placed`. Until then the status is `PREPARING`.

**Model install (owner decision O2).** On an explicit local-owner click,
`InstallModel` downloads the pinned publisher revision to a private staging
file. The agent uses HTTPS, including redirects, a generic client name, and
byte ranges to resume an interrupted download. The download and the printed
hint use the same URL, size and SHA-256 pin. The agent checks size, digest
and format, trial-loads, then activates with `origin: install` using the
receipt journal. `CancelInstall` keeps the staged bytes for another click
and leaves the current model alone. The indicator shows size, progress and
a retry message. The app never downloads or opens the model.

### 2.8 Quotas

| Bound | Value | On violation |
|---|---|---|
| Principal | local owner on loopback only | `PermissionDenied` |
| Captures per host | 1 active, from `Start` to its outcome; no queue (decided) | `ALREADY_ACTIVE`, before the microphone opens |
| Inference | on one dedicated blocking thread, never the tonic runtime; Whisper's own worker count fixed (§3) | — |
| Capture duration and bytes | 600 s, 38,400,000 bytes | `TOO_LONG` |
| Frame size | 32,000 bytes, a multiple of 4 | `INVALID_AUDIO` |
| Rate | Replay may send at transport speed within the capture and frame limits | — |
| Start, open and stall | `Start` within 2 s of the stream opening; `Started` within 10 s of `Accepted`; after `Started`, no 3 s gap | `InvalidArgument`, `MIC_TIMEOUT`, `STALLED` |

There is no time-window quota, because the only admitted principal is the
host's own owner and only one capture runs at a time (O8).

### 2.9 What stays in the client

The client keeps microphone permission (its bundle string, D13), device
selection and capture (D1, on its capture thread), framing and the silence
filter (D2, §2.3), destination binding (D8), insertion (D9), the indicator,
and the `SttToggle` shortcut and menu (D10, D11). The app retains each take
in memory until delivery, discard, destination close or quit. The agent
owns the model and inference code.

### 2.10 iOS (IPHONE-DICTATION, decided)

The iOS app keeps Apple's recognizer as an OS input device. Its text enters the
local input draft (or `VoiceInput::Transcript`, D15) and is sent by the
existing phone actions. The phone bridge gets no `Dictate` route and no
dictation scope. The audit (G1, G5) verifies:

- the mobile crate graph has no `cpal` or `whisper-rs`;
- the iOS app bundle contains no Whisper or ggml model and no transcription
  backend;
- recognition runs only through the OS speech interface.

The Swift app is in its own repository, so slice 0 records its recognizer
configuration (on-device or server-assisted) as v6 behaviour and does not
change it.

### 2.11 Agent-down and link behaviour

- If the status is not `READY`, or the link is down, unauthenticated or
  outdated, `SttToggle` opens no capture. The indicator shows the reason, for
  example "Agent stopped · Start", "Update agent", "Speech model missing",
  "Dictating elsewhere" (`ACTIVE`) or "Dictation off", and offers the Stage 8
  repair action where one exists.
- After a lost link, agent restart, stream stall or result timeout, the
  client waits for Ready and replays the retained take once with a new
  capture ID. If the microphone is still recording, the replay catches up
  and continues from the same buffer without reopening the device.
- If replay fails, the indicator keeps a Retry action and the reason. Click
  Retry or press Ctrl-Space to send the same audio again. Ctrl-Space during
  automatic recovery or transcription leaves the take in place. Discard
  releases it. Only a result from the current request can reach the
  original destination.
- **`stt_enabled` is live.** GPUI follows it through `HostSettings.Watch`
  and the agent through its settings snapshot (v6 read it once at startup).
  Turning it off makes the next toggle show "Dictation off". A capture the
  agent has already accepted runs to its outcome. Turning it on makes
  dictation available without a restart.

### 2.12 One GPUI per root, without a client lock file (decided)

Row W3 lists what the GPUI lifetime lock does today. After Stage 9 GPUI
writes no lock file and creates no root directory. Its four jobs go as
follows:

- **Desktop-root lease (W3 d).** This goes with the writers it fences: the
  task host (1(b), Stage 8 W8/W9), the desktop store (Stage 4 I11) and the
  connect form (Stage 4 slice 3). The agent holds the source
  `.task-host.lock` from activation on (Stage 4 §2.2), so Iced stays fenced.
  Slice 0 reports a surviving `hold_source` as a Stage 4 or 1(b) gap.
- **Recovery marker (W3 c).** Stage 6, with W4.
- **GPUI root fence for `ActivateDesktopState` (W3 b).** The agent takes it.
  For that one call it acquires the GPUI root's `.task-host.lock` itself
  (`StateLock::acquire_named_in_existing_root`, on a blocking thread, held
  only while it reads and hashes the files). The only programs that write
  the GPUI root are GPUI builds older than Stage 4, and those hold that lock.
  So a busy lock means an older GitTerm is running, and activation is
  refused with "An older GitTerm is still running; quit it and retry". A
  Stage 9 GPUI holds no lease and writes nothing there, so it needs no
  fence. The agent advertises `desktop_fence_v1`. A Stage 9 GPUI that must
  send `ActivateDesktopState` to an agent without it shows **Update agent**
  and does not mount. That case only arises on a Mac that skipped Stage 4's
  activation.
- **Single instance (W3 a).** Normal launches (Dock, Finder, `open`, opening
  a URL or a file) go through LaunchServices, which activates the running
  GPUI instead of starting a second one. That is unchanged and needs no
  code. A second **process** (running the binary directly, `open -n`, a
  second copy of the bundle) is refused **by the agent**:
  - Each GPUI sends `gitterm-gpui-instance: <uuid>`, its pid and its root
    key (`live`, or `preview:<canonical Preview root>`) on its local-owner
    `Lifecycle.Watch`, the stream Stage 8's `AgentHealth` holds open for
    GPUI's whole life.
  - The agent keeps one in-memory claim per root key while that stream is
    open. A second instance with the same key gets
    `FailedPrecondition{GPUI_ALREADY_RUNNING, pid}` on its `Handshake` and on
    every local-owner call. It shows "GitTerm is already running", activates
    the other process (`NSRunningApplication`, in process, by pid) and quits
    without mounting.
  - The claim ends when the stream ends. The kernel closes the socket when
    the holder quits or crashes, so a relaunch is admitted at once.
  - Live and Preview have different keys and still run side by side, as
    today. After an agent restart the first instance to reconnect gets the
    claim, and the other is refused on its reconnect.
  - With the agent down, a second instance can start (today it could not;
    §6.20). It mounts nothing that writes, because no client writer is left,
    and the agent refuses it once the agent is back. Both processes may
    append to `gpui.stderr.log` in that window. Rotation is a rename, so the
    worst case is a lost log line.
  - Capability `gpui_claim_v1`. Stage 9 GPUIs need the Stage 9 agent anyway
    (the floor, §5 slice 5).
- **Tests (slice 5):** `second_gpui_instance_refused_by_agent` (two fixture
  clients with the same key: the second is refused; after the first stream
  closes a new one is admitted; a Live and a Preview key are both admitted);
  `gpui_creates_no_lock_file` (an isolated launch and quit leaves no
  `.task-host.lock` and creates no directory except the `gpui.stderr.log`
  directory); `activate_desktop_state_fenced_by_agent` (a fixture holding the
  GPUI root lock as an older GPUI gets the refusal; with none, the agent
  takes and releases the lock).

### Slice 5C browser and GPUI floor review

Fable reviewed these changes and the coordinator approved them on 12-27.
These changes supersede the earlier local browser fallback and lease plan.

- **R1b.** Keep the browser push capability gate. A Ready link without
  `task_host_browser_push_v1` shows "Browser unavailable", renders the bar
  once, sends no request on show or Open, and registers no timers in 60 s.
- **R2b.** A show that starts no fetch redraws the browser bar. Losing the
  link while hidden and then showing sends no request and renders the bar
  once. A dirty push-capable show still sends one request and renders the
  bar once.
- **R3b.** A failed display fetch stays dirty. The callback only starts a
  trailing fetch if a revision arrived during the request. A visible failed
  fetch stays at one request and zero timers for 60 seconds. Hide and show
  retries once and clears the error after success.
- **R4b.** Delete the three local fallbacks and `Full`. Snapshot requests
  require an explicit mode. Missing and `full` modes fail decoding before
  caller admissions or labels change. The 70-pane push budgets stay in force.
- **R5b.** Remove the client's `.task-host.lock`, `.stage4-n-client.lock` and
  `.stage4-v-client.lock` leases together, including standalone Preview task
  host startup. The desktop store takes a path for the historical presentation
  root. The client leaves any existing lock files and `live-source.json`
  intact. First Live activation completes the settings move before restart so
  the agent's floor selects Live. The file-descriptor inventory allows
  a Stage 9 process without cutover leases. Preview's in-memory save queue opens no
  `.writer` file, and the legacy writer API is behind `agent-host`.
- **R6b.** A guard owned by the Watch response stream releases the claim at
  disposal without sending an event. On a conflict, an exited holder PID
  permits the replacement. The same instance can reconnect, and disposal of
  its old stream cannot clear the replacement claim. Competing Handshake and
  owner RPCs use the same admission check. There is no claim timer or idle
  wake. Live and Preview claims use separate root keys.
- **R7b.** Fence the root only around the agent's P digest and source reads.
  Active P does not open the lock. A busy lock before P activates produces
  the older-GitTerm refusal. An available lock is released with the existing
  file left in place. An absent root supplies no files and is never created
  to acquire the fence.
- The Stage 9 client marker is required on local owner requests at runtime.
  The Stage 4 floor file still records only migrations, so replacing the app
  and agent with Stage 8 does not leave a Stage 9 marker behind. The local
  owner interceptor, owning legacy bearer and TaskHostLink check the floor.
  Relay admission checks the same floor before stripping local metadata.
  Older remote Macs keep their R1 client paths, including the Claude
  guidelines seed for a remote launch with no tools workspace.

## 3. R4: bounded processing, latency and memory

**Cost per event at real size** (70 panes, about 40 workspaces, a 10,000-event
chat):

| Path | Work | Fan-out |
|---|---|---|
| Chat or terminal event | Zero dictation work | 0 |
| Idle, dictation enabled | No STT timers, threads or waits. One `WatchStatus` stream per installation, silent until a state change | 0 renders |
| Captured audio | Per cpal callback, on CoreAudio's I/O thread: downmix and one `try_send`, O(samples). On the capture thread: running statistics, incremental resample, framing, one queue push, O(samples) (§2.3). Per 100 ms: one 6.4 kB gRPC message over loopback. Agent: one `Vec` append | 0 renders per frame |
| Connecting | One status read at the toggle (and one prompt request when not determined); one stream open | Only the indicator entity: one render per step change (at most 3) |
| Recording indicator | 500 ms pulse | Only the indicator entity (today the whole `Shell`, D10). No pane renders |
| Transcription | Agent: one job on the inference thread. Client: at most 10 progress events | Only the indicator entity, at most 10 renders |
| Result | One insertion into the originating composer or PTY | That pane only |
| Status change | One event | Only the indicator, and the menu context on its next build |

**Whisper threads and the rest of the agent.** The inference thread calls
`FullParams::set_n_threads(min(4, available_parallelism))`, the value v6 gets
from whisper.cpp's default (`whisper.cpp:5927` in the locked
`whisper-rs-sys 0.14.1`), set explicitly so an upgrade cannot change it.
Whisper therefore uses at most 4 worker threads. The tonic runtime, the PTY
reader threads and the chat event path keep their own threads; inference
never runs on them and holds no lock they take. The inference thread runs at
QoS `USER_INITIATED` (the user is waiting, as in v6's GPUI background
executor); slice 0 confirms that Whisper's worker threads inherit it. On the
gate machine (18 cores, 6 performance cores) that leaves at least 2
performance cores and every efficiency core for the rest of the agent. The
bar below checks that inference does not starve PTY and chat I/O.

**Latency bar, measured on the gate machine in slice 0, then in slices 2
and 3.** Fixtures are generated at test time with macOS `say` into 16 kHz f32
at 3, 10, 30, 60 and 600 s, with known text. No audio is committed, because
the repository is public.

- **Baseline:** today's in-process path. That is `Transcriber::load` plus
  `transcribe` on the f32 samples, which is what GPUI runs (D3), timed from
  stop to text.
- **Candidate:** the agent **as launchd starts it from the installed plist**:
  a scratch launchd label (the Stage 7 bench-agent pattern, never the user's
  job) whose plist is written by the same install code (`BIN/install.rs:123-150`),
  so launchd's default resource policy for a job without `ProcessType`
  applies as it will in production. Timed from `Finish` sent to `Result`
  received, over the real loopback listener, with f32 frames. 10 runs at each
  length.
- **Bar at each length:**
  - agent p50 ≤ baseline p50 + 100 ms, and agent p95 ≤ baseline p95 + 250 ms;
  - **toggle to first captured sample**, compared with v6: the time from
    the `SttToggle` action to the first cpal callback that delivers samples.
    v6 measures `Recorder::start` on the UI thread to its first callback;
    Stage 9 measures toggle → `Start` → `Accepted` → capture-thread spawn →
    device open → first callback. Bar: Stage 9 p95 ≤ v6 p95 + 30 ms, with
    authorization already granted, 20 runs on the same input device (the
    loopback device slice 0 names; the mini has no built-in microphone).
    Anything said before the first sample is lost in both builds, so this is
    the number that decides whether the first word is clipped;
  - transcripts byte-identical to the baseline's;
  - **no starvation:** during a 60 s inference, the round trip of a byte
    through an agent PTY running `cat` stays within its idle p95 + 10 ms at
    p95, and a chat event from a fixture provider reaches the client within
    its idle p95 + 10 ms at p95.
- If the bar fails only under launchd, the fix is a decision (O11), not a
  change made in passing.
- The model is loaded per request, as in v6 GPUI, so load time appears in both
  arms. Keeping the model resident would be a cache, so it is a separate
  decision (O1), not part of the bar.
- The gate machine's model identifier and the numbers go into the slice 2 and
  slice 3 PRs.

**Memory.**

- **Client:** one retained 16 kHz f32 take growing to at most 38.4 MB at ten
  minutes, a bounded device channel (384 kB at 48 kHz), and transient wire
  frames. The silence statistics are running counters.
- **Agent:** one capture at a time. The f32 buffer grows as frames arrive,
  up to 38.4 MB, and is passed to Whisper without a copy. Total RSS also
  includes the loaded model and Whisper state. There are no queued recordings.
- After each job, agent RSS returns to within 20 MB of its pre-job value. A
  test asserts this over 20 consecutive 30 s jobs.

**Budgets.** Run the unchanged
`idle_redraw_tests::big_workspace_attention_pulse_budget` after slices 3 and 6.
Add a Stage 9 assertion to the same fixture: with dictation enabled and the
status stream connected, there are zero STT renders, zero frames, zero status
events and no capture thread in the ten idle seconds. A recording fixture
asserts that `Shell` renders do not increase from the pulse: 20 indicator
renders in 10 s, no pane renders.

## 4. The final client guard

**Where the checks run (decided).** CI runs only after merge, so it cannot
gate a PR. G1–G4 are steps of `scripts/check-client-ownership.sh`, which the
**local mini gate** (the root and GPUI gate run the coordinator starts on the
mini before every PR) calls. CI runs the same script after merge as a
second line. Until slice 6 connects the strict script, the existing
shipped-graph gates and root source scans still run in CI. G5 runs on the
mini (below). Each check has a negative control that proves it detects a
violation.

**Structure (decided).** Core's spawn, listen, watch and write entry points
go behind core's `agent-host` feature, as Stage 8's compile probes already do
for its own (`log_server::start_server`, `start_server_on`,
`editor::launch_command`, `turn_snapshots::maintain`, `maintain_cancellable`,
the file page and artifact writers). Stage 9 adds the rest (slice 5):
`git_status::git_command`, the spawning `gh_identity` functions,
`attention_notifications::post_notification_script`,
`preview::WriterLease::{claim_writer, replace_layout}`,
`atomic_file::write_atomically`, `merge_plan::write_atomically`,
`codex_exec::{Watcher, Libproc}`, `task_mcp::prepare_on`, the harness launch
entry points, `remote::token::resolve_token_ref`,
`git_facts::{run_git_records, git_text}`, `review::collect`'s git spawn,
`issues::fetch_round`, `find_watch`, and the `notify`, `warp` and `axum`
dependencies, which move from `runtime` to `agent-host`.
**`gitterm-browser` gets the same structure** behind its existing
`agent-host` feature (`crates/gitterm-browser/Cargo.toml`, which enables
`gitterm-core/agent-host`): the Chrome launch, CDP and recording listeners,
the MCP child, the recording spawn, the agent browser launch and the profile
writes, and its direct `axum` dependency (`crates/gitterm-browser/Cargo.toml`,
`axum = "0.8"`), which becomes optional under that feature. Whatever GPUI
still needs from that crate (types and read-only
helpers) stays outside the feature. GPUI then cannot call any of these
without enabling `agent-host` on either crate, and G1 proves it does not.
The core-side scan pins what is left outside the feature; G2 covers calls
written directly in GPUI, and G4 the linked result.

**Core-side scan** (`tests/client_ownership_core_scan.rs`, slice 0, part
of the guard from slice 6). It uses the same production-only parser as the
§1.2 scan, over `crates/gitterm-core/src` and `crates/gitterm-browser/src`.
It finds every spawn, listen, watch and write site, using G2's symbol list
(processes, files, listeners, watchers, the async crates and `open`). A site
inside an item or module gated by `#[cfg(feature = "agent-host")]` (or a
feature that implies it) is skipped. Every other site must be a row of
`gpui/ownership-guard/core-allowlist.toml`, keyed by file, enclosing
function and pattern, with a reason. The reason is either "agent only, not
yet gated" (it names the slice 5 move) or "reachable from GPUI" (it names the
§1.2 row that owns the GPUI call). Each row names its Stage 9 cutover or a
reviewed client-owned ID, and gives the reason for the current site. After
the cutovers, only client-owned rows remain. A site with no row fails, and
so does a row with no site. The list of functions in this
file is the §1.2 wrapper list. Negative control: a fixture source string
with an ungated `tokio::process::Command::new` in a core function that has
no row.

**G1 · Dependency edges** (`scripts/check-client-ownership.sh`):

- `cargo tree -i` cannot be used: on this lockfile, a package that is absent
  from the selected graph and a name that does not exist both exit 101 with
  "package ID specification … did not match any packages", the same code as
  a real failure (checked on `9a312379`). A presence check is no good
  either. `axum` reaches the GPUI graph through `tonic` and `gitterm-browser`,
  and `notify` through `gpui-component`, so "no `axum` or `notify` line"
  could never pass. Real use is G4's job and the core-side scan's.
- G1 is therefore an **edge check**. It prints the whole graph with depth
  prefixes:
  `scripts/cargo.sh tree --manifest-path gpui/Cargo.toml --workspace --locked --features stt -e normal,build --prefix depth -f '{p}|{f}'`.
  The command must exit 0, and its output must contain the `gitterm-gpui`
  package line (a sanity check that the graph was printed). Any other exit
  fails G1 as an error, distinct from a violation. In a workspace each
  package has one unified feature set, so its children are the same at every
  occurrence. The parser reads them at the expanded occurrence (the lines at
  depth d+1 after it, up to the next line at depth ≤ d).
- **Edges:** neither `gitterm-core` nor `gitterm-browser` has a direct child
  named `notify`, `warp`, `axum`, `whisper-rs` or `whisper-rs-sys`.
- **Features:** the `gitterm-core` line's feature list has none of
  `agent-host`, `claude-native-host`, `acp-host`, `legacy-iced-host` or
  `stt-inference`, and the `gitterm-browser` line's has no `agent-host`. The
  GPUI dev-dependencies enable some of these for tests; `-e normal,build`
  excludes them (checked: today the core line shows
  `codex-trust,default,runtime`).
- **Crates GPUI must never link:** no `whisper-rs` or `whisper-rs-sys` line
  anywhere in the GPUI graph. Nothing else in the graph pulls these, so
  presence is the right check for them.
- The `gitterm-terminal` line has no `test-local-pty` (P8).
- The same full-graph search for `-p gitterm-mobile` finds no `cpal` or
  `whisper-rs`.
- **Negative controls:** fixture manifests with `gitterm-core/agent-host`
  enabled, with `gitterm-browser/agent-host` enabled, with `stt-inference`,
  and with a direct `notify` dependency added to a fixture copy of
  `gitterm-core` must each fail as a violation. A manifest path that does not
  exist must fail as an error.

**G2 · Disallowed calls in shipped GPUI code.** This check is aware of cfg and
resolves paths. Put `gpui/ownership-guard/clippy.toml` outside the default
lookup, so normal `--all-targets` Clippy and tests are unaffected. The
mini gate (and CI after merge) runs:

```
CLIPPY_CONF_DIR=gpui/ownership-guard scripts/cargo.sh clippy --manifest-path gpui/Cargo.toml \
  --workspace --locked --features stt -- -D clippy::disallowed_methods -D clippy::disallowed_types
```

That command covers lib and bin targets only, which is the shipped code,
`gpui/src/` included.

- **`disallowed-methods`** (slice 0 resolves each path against the merged
  code):
  - processes: `std::process::Command::new`, `tokio::process::Command::new`,
    `std::os::unix::process::CommandExt::exec`, `libc::fork`, `libc::vfork`,
    `libc::posix_spawn`, `libc::posix_spawnp`, `libc::execve`,
    `libc::execvp`, `async_process::Command::new`,
    `smol::process::Command::new`;
  - opening with the platform's opener as a process: `open::that`,
    `open::that_detached`, `open::that_in_background`, `open::with`,
    `open::with_detached` (`open` is in `gpui/Cargo.lock`; GPUI uses
    `cx.open_url`, Stage 8 E3/E4);
  - providers (PI-CHATS): the provider and launch entry points in
    `gitterm_core::harness::local_launch`, `gitterm_core::harness::claude`,
    `gitterm_core::codex_runner`, `gitterm_core::codex_exec`, and the Pi
    launch entry point;
  - files (std): `std::fs::write`, `std::fs::File::create`,
    `std::fs::File::create_new`, `std::fs::File::options`,
    `std::fs::File::set_permissions`,
    `std::fs::OpenOptions::{write, append, create, create_new, truncate}`,
    `std::fs::{create_dir, create_dir_all, rename, copy, hard_link, set_permissions, remove_file, remove_dir, remove_dir_all}`,
    `std::fs::DirBuilder::create`, `std::os::unix::fs::symlink`,
    `libc::open`, `libc::openat`;
  - files (async-fs, smol): `async_fs::{write, copy, rename, create_dir, create_dir_all, hard_link, remove_file, remove_dir, remove_dir_all}`,
    `async_fs::File::create`, `async_fs::OpenOptions::new`,
    `async_fs::DirBuilder::create`, and their `smol::fs::` re-exports;
  - files (tokio): `tokio::fs::{write, copy, rename, create_dir, create_dir_all, hard_link, symlink, set_permissions, remove_file, remove_dir, remove_dir_all}`,
    `tokio::fs::File::create`, `tokio::fs::OpenOptions::new`;
  - files (tempfile): `tempfile::tempfile`, `tempfile::tempfile_in`,
    `tempfile::tempdir`, `tempfile::tempdir_in`,
    `tempfile::NamedTempFile::{new, new_in, persist, persist_noclobber, keep}`,
    `tempfile::Builder::{tempfile, tempfile_in, tempdir, tempdir_in}`,
    `tempfile::TempDir::{keep, into_path}`;
  - core writers, kept as a second line behind `agent-host`:
    `gitterm_core::atomic_file::write_atomically`,
    `gitterm_core::merge_plan::write_atomically`,
    `gitterm_core::preview::WriterLease::replace_layout`;
  - listeners: `std::net::TcpListener::bind`, `tokio::net::TcpListener::bind`,
    `std::net::UdpSocket::bind`, `tokio::net::UdpSocket::bind`,
    `std::os::unix::net::UnixListener::bind`,
    `tokio::net::UnixListener::bind`, `async_net::TcpListener::bind`,
    `async_net::UdpSocket::bind`, `async_net::unix::UnixListener::bind`,
    their `smol::net::` re-exports, `warp::serve`, `axum::serve`,
    `gitterm_core::log_server::start_server`,
    `gitterm_core::log_server::start_server_on`;
  - watchers: `notify::recommended_watcher`,
    `notify::Watcher::new`, `notify::PollWatcher::new`, `libc::kqueue` and
    `libc::kevent`;
  - STT: `gitterm_core::dictation::Transcriber::load`,
    `gitterm_core::dictation::transcribe`;
  - every writer, launcher and timer symbol already listed by the 1(b), 3, 4,
    6, 7 and 8 guards, so one list covers them all.
- **`disallowed-types`:** `whisper_rs::WhisperContext`,
  `std::process::Command`, `tokio::process::Command`,
  `async_process::Command`, `std::net::TcpListener`, `std::net::UdpSocket`,
  `async_net::TcpListener`, `tokio::fs::File`, `async_fs::File`,
  `std::fs::DirBuilder`, `tempfile::NamedTempFile`, `tempfile::TempDir`.
- **Host entry points:** `check-agent-only-host-apis.sh` compile-probes
  the absent core and browser APIs. The Clippy list covers callable paths
  and APIs whose optional host dependencies or features are absent from the
  shipped graph. A required path that Clippy cannot resolve fails G2.
- **The list is pinned.** `client_ownership_clippy_list_is_complete` parses
  `gpui/ownership-guard/clippy.toml` and checks the count of unique method
  and type paths. Review the count when adding or removing an entry.
- **Timers, threads, runtimes and watchers.** The production-only source
  check finds GPUI timers, Tokio time calls, `std::thread::sleep`, thread
  and runtime builders, and `smol::Timer`. It inspects loops in async blocks
  and closures passed to `cx.spawn`, `cx.spawn_in`, `cx.background_spawn`,
  `background_executor().spawn` and `tokio::spawn`, along with watcher calls.
  The inventory pins the file, function and pattern with its owner and
  reason. An unlisted site, unrecognized owner or stale row fails.
- **Exceptions.** The only accepted form is
  `#[allow(clippy::disallowed_methods, reason = "client-owned: <row>")]` (or
  `disallowed_types`) directly on a function or a statement.
  `tests/client_ownership_guard.rs` lists every such attribute and fails on
  any whose row is not in its reviewed `CLIENT_OWNED` table (file, symbol,
  reason). The client-owned sites are `S/os_activation.rs` (`/bin/launchctl`
  with `print`, `bootstrap` or `kickstart` only), `gpui.stderr.log` (W1),
  the Safe Mode marker (W2), the presentation outbox (W15, pinned by the
  core-side scan), and the startup retry marker (W16). Slice 5 removes the
  lifetime lock (W3) and the Preview compatibility spawns. The
  test also fails if a table row no longer exists, so the table cannot go
  stale. It **rejects** any other way of silencing the lints in production
  code: an inner `#![allow(…)]`, an `allow` on a `mod`, `impl` or `use`
  item, `#[expect(…)]`, `#[cfg_attr(…, allow(…))]`, and any `allow` of
  `clippy::all`, `clippy::style` (the group both lints belong to) or
  `warnings`.
- **Negative controls:** a fixture crate,
  `tests/fixtures/ownership-guard-negative`, with one planted
  `Command::new`, one `tokio::fs::write`, one `NamedTempFile::persist`, one
  `UdpSocket::bind`, one `Transcriber::load`, one
  `async_process::Command::new`, one `async_fs::write`, one `open::that` and
  one `std::fs::DirBuilder::create`, plus references to `libc::kqueue`
  and `libc::kevent`, linted with the same `CLIPPY_CONF_DIR`, must report
  all eleven. Fixture source strings for the
  exception and timer checks (a module-level allow, a `cfg_attr` allow, an
  `expect`, an `allow(clippy::all)`, a timer loop not in the table) must each
  fail.

**G3 · Source literals and the agent's graph.**

- No `gitterm_core::dictation::Transcriber`, `"models"` or `ggml-` model
  names in `gpui/src`, `gpui/crates` or `crates/gitterm-mobile` production
  code.
- No `cpal` or `Recorder` in `src/agentd` or `src/bin/gitterm-agent`. The
  agent never opens a microphone, even though it keeps its embedded string
  (ICED-RETIRE-SCOPE).
- **The agent's graph.** The root crate builds the agent and, while it still
  compiles, Iced. Slice 0 checks whether `src/main.rs` still compiles on
  `v6` (Stage 2(c) deletes the Iced runtime). Once it does not, slice 1 sets
  the root crate's feature to `stt-inference` only, and G3 adds the
  full-graph search (as G1) for the root package: no `cpal` line. If Iced
  still compiles at slice 0, that graph check waits for it, the root keeps
  `stt` = both, and the coordinator gets it as a Stage 2(c) gap.
- This extends the union of the earlier stages' file-name guards.
- **Negative control:** fixture strings in the guard's own unit test, as in
  `historical_guard_checks_production_after_inline_test_items`, and a
  fixture root manifest with `stt-capture` for the graph check.

**G4 · Shipped binary and bundle.**

- **Imports** (mini gate on every PR, on the release binary the gate builds
  with `scripts/bundle-gpui.sh`; CI repeats it after merge on the binary
  from the "GPUI release and bundle (macOS only)" step,
  `.github/workflows/ci.yml:56`): `nm -u` on `gitterm-gpui` lists its
  imported symbols. The check fails on any import from the **watched set**:
  `FSEventStreamCreate` (and `FSEventStreamCreateRelativeToDevice`),
  `listen`, `accept` (and `accept$NOCANCEL`), the `xpc_connection_create`
  family (`xpc_connection_create`, `xpc_connection_create_mach_service`,
  `xpc_connection_create_from_endpoint`), and the LaunchServices open family
  (`LSOpenCFURLRef`, `LSOpenFromURLSpec`, `LSOpenFromRefSpec`,
  `LSOpenURLsWithRole`), unless the symbol is in the reviewed allowlist
  `gpui/ownership-guard/imports.txt` with a reason.
- **Not watched:** `kqueue` and the spawn family (`posix_spawn`,
  `posix_spawnp`, `fork`, `vfork`, `execve`, `execvp`). Today's binary
  imports them through std, tokio and GPUI's own run loop, so an import
  check cannot tell a new use from an old one. G2, the core-side scan and G5
  cover them. `bind` is not watched either, because outbound sockets import
  it too; `listen` and `accept` mark a listener.
- G4 catches a new kind of call (a watcher, a listener, an XPC launch, a
  LaunchServices open outside `NSWorkspace`) that reaches the binary by any
  path, including a dependency. Slice 0 records today's import set, and any
  watched symbol it already contains becomes an allowlist row with its
  owner, or a finding for the coordinator. Slice 6 pins the list.
- **Bundle** (an extension of `scripts/verify-gpui-bundle.sh`):
  - `nm -a "$APP/Contents/MacOS/gitterm-gpui"` has no `whisper_init`,
    `whisper_full` or `ggml_init` symbols. The bundled agent binary must have
    them, as a sanity check.
  - The GPUI `Info.plist` keeps `NSMicrophoneUsageDescription`.
  - `codesign -d --entitlements -` shows no entitlement beyond today's.
  - No `*.bin` model file in the bundle.
- **Negative controls:** the import check on a fixture binary that calls
  `FSEventStreamCreate`, and one that calls `listen` and `accept`, must fail.
  The bundle check on the last pre-Stage-9 bundle (whisper symbols) must
  fail.

**G5 · Runtime process audit** (`scripts/audit-client-runtime.sh`).

The coordinator and Fable approved this revision on 2026-12-27. The 52-case
driven UI run, disposable login and activation catalog are superseded.

- **Every gate and macOS CI.** Run `audit-client-runtime.sh idle <bundle> <sampler>`
  on the shipped bundle with an isolated HOME, config roots and TMPDIR. Launch,
  idle for ten seconds and quit in two states, first without an agent and then
  with the audit's own bundled loopback agent. Both use Preview to avoid Live
  enrollment in the login Keychain. The disposable agent uses the existing
  private fixture Keychain interposer. The app is neither interposed nor driven
  through the UI. Sample children every 25 ms, check TCP/UDP/UNIX listeners once
  a second and diff the whole HOME tree. The snapshot observes the tree shared
  with the fixture agent and cannot assign its writes to a process. The with-agent
  fixture seeds the agent's empty Preview scratch lease before the comparison.
  An unexpected change, listener or child fails the check.
- **Trace coverage.** The checked
  [runtime coverage table](../gpui/ownership-guard/runtime-coverage.md) maps each
  of the 13 scenarios and four agent states to a trace, a justified shared
  route or release proof. It identifies which entry point is exercised. The
  interposer includes the Darwin rename, clone, copy, directory, link, symlink
  and descriptor-truncate variants. A rootless control starts a real
  `vfork` child and proves the descendant sampler detects it. A normal C
  interposer cannot wrap `vfork` safely because the child shares the caller's
  stack. Endpoint Security supplies independent process events at release.
- **Installed release proof on the mini only.** The operator closes GitTerm
  before running the release mode. G4 checks the installed executable and
  signature. The capture must show the process exec with that path, signing
  identifier, team and CDHash. It subscribes before launch and verifies create,
  rename, delete and exec probes both before launch and at the end. Global and
  per-event sequence gaps fail. The audited process set follows every exec of
  that image and its descendants by audit token, including overlapping restarts.
  The printed results contain only followed process effects, proof status and
  audit diagnostics. The system-wide raw capture stays on that Mac in a private
  mode-0700 directory. The release cap is 90 minutes.
- **Release scenarios.** The operator uses `mark "<scenario>"` in a second
  terminal. The mark is a file creation in the same capture, and marks made
  with no live audited app fail. The first verified exec starts startup and
  the startup mark ends it. Bracket the other actions with two marks. Mark quit
  before quitting and run `finish` once GitTerm has closed. Startup, quit,
  Open in browser and Start agent require their captured exec, exit,
  app-responsible click-target exec and exact launchctl bootstrap or kickstart
  vector, respectively. Missing evidence is **not proven**. For the remaining
  actions, paired marks delimit the operator's observation and the audit checks
  the captured process effects in that interval. Include 65 seconds of idle
  with zero followed file activity or process launches. The optional Swift
  helper requires a live capture member with the matching executable path and
  running code hash. It needs Accessibility only when used to drive a window.
- **Allowlist.** Derive HOME and config roots from the real launch environment
  for the installed proof. Filesystem exceptions are the framework caches,
  Saved Application State, W1 scoped stderr and rotation, W2 startup marker,
  W15 presentation outbox and atomic staging, and W16 retry marker. A model
  open, mutation outside the allowlist or unexpected descendant or
  app-responsible launch fails. The OS may omit a responsible token, and a
  browser already running may open a URL without an exec. Use G2 and G4 for
  the former blind spot and mark the latter unproven.
- **Controls.** The last-v6 disposable bundle's rootless Preview startup must
  show `.task-host.lock`. The run also reports a Preview agent child if the old
  bundle starts one headlessly. Model open, `osascript` and the
  `settings.json` write are proven by the reader's negative controls only.
  Outdated on the shipped binary remains unproven without a real outdated
  agent observation. Deliberate sequence gaps must exit 2.

**Release proof** (master plan, run and recorded in the Stage 9 PR):

1. G1–G4 and the core-side scan pass in the local mini gate on the release
   head, and again in CI after merge, for every supported client, including
   Preview and Safe Mode builds. The 1(b)–8 guards still pass. The
   Stage 2 packaging guard confirms that no Iced entry point (D14) ships.
2. G5 passes both states at the gate and records the installed release proof
   on the mini with a 65 s idle phase and no dropped events. Its negative
   controls detect their planted effects. The separate dictation evidence in
   §3 still requires the mini's approved input and remote-call setup.
3. **Client-closed proof.** With every client closed, restart the agent
   against a fixture with active workers and uncertain receipts. Verify each
   outcome, retained identity and task and phone recovery (the Stage 5 and 6
   fixtures). With no client open, the STT status stream is silent and no
   inference runs.
4. **Budgets.** Run the desktop redraw budget and the agent idle CPU budget,
   and compare per-feed work at 70 panes, 40 workspaces and a 10,000-event
   chat with the slice 0 baselines. Record the dictation latency and memory
   table from §3.
5. **iOS.** Record the audit of the iOS bundle and recognizer configuration
   (§2.10) and the mobile crate graph.
6. Record the actual repository (`cargo fmt -- --check`, both Clippy runs,
   `cargo test` with and without `excalidraw`, the GPUI workspace Clippy and
   tests) and GPUI and mobile verification results before declaring the
   migration complete.

## 5. Slices, in order

Each slice is one PR that is correct on its own. Every listed test fails if
its slice is reverted.

| # | Slice | Contents | Tests that fail on revert |
|---|---|---|---|
| 0 | Precondition, measurement and inventory test | Merge `origin/v6`; the precondition checks above (P2's recorded vector included); measure the in-process latency and memory baseline (§3, `examples/stt_bench.rs`, development only), v6's toggle-to-first-sample time, and the launchd-started candidate's environment; name the mini's loopback input device for §3 and G5; build the microphone probe bundle and record the TCC results (§2.5); pin the `ggml-base.en.bin` digest; record the iOS recognizer configuration; resolve G2's symbol paths; record G4's current import set; check whether `src/main.rs` still compiles (G3); check P11 and W12 reachability, and whether `hold_source` and the recovery marker survive (W3, W4). Add `tests/client_ownership_inventory.rs`: it runs the §1.2 scan and compares the sites with `gpui/ownership-guard/inventory.toml` (one row per site, keyed by file, enclosing function and pattern, with its owner). Add `tests/client_ownership_core_scan.rs` and `core-allowlist.toml` (§4), from which the §1.2 wrapper list is derived | `client_ownership_inventory_has_an_owner_for_every_site`: fails on a site with no row, on a row with no site, and on a row whose owner is an earlier stage (reported as that stage's gap). Its negative control plants an unlisted `Command::new` in a fixture source string. `core_scan_pins_every_ungated_site` (negative control: an ungated `tokio::process::Command::new` with no row) |
| 1 | Core feature split and streaming framing | `gitterm-core`: `stt-capture = [cpal]` (`Recorder`, downmix, incremental resampler, f32 framer, running stats) and `stt-inference = [whisper-rs]` (`Transcriber`, with progress and abort hooks and the explicit thread count). GPUI selects both until slice 3; the root default `stt` selects inference. No GPUI behaviour change | `chunked_resampler_matches_whole_buffer` (random input at 44.1/48/16 kHz, arbitrary chunk splits, bitwise-equal f32); `running_stats_match_should_transcribe` (the threshold edge cases from `C/dictation.rs:347-358`); `f32_framer_emits_100ms_frames_and_flushes_tail`; `capture_feature_builds_without_whisper` (CI `cargo check -p gitterm-core --no-default-features --features stt-capture`) |
| 2 | Agent `Dictation` service (additive) | Proto, service, status and watch, admission, quotas, the inference thread at `USER_INITIATED`, the one-time transfer and adoption, capability `dictation_v1`. No client uses it yet | `dictation_admits_only_local_owner` (shared bearer on loopback and remote, phone, wrong token); `start_refused_before_accept_when_disabled_missing_incompatible_preparing`; `second_start_gets_already_active` (while receiving and while transcribing); `limits_refuse_oversize_frame_unaligned_bytes_seq_gap_too_long`; `ten_minute_agent_memory_and_result_latency` (transport-speed replay); `stall_fails_capture_after_3s`; `cancel_aborts_inference` (abort-callback count > 0, no `Result`); `dropped_stream_frees_buffer`; transfer: `transfer_refuses_symlink_hardlink_wrong_owner_bad_magic`, `transfer_resumes_after_interrupt`, `receipt_prevents_second_import`, `deleted_agent_model_is_missing_not_reimported`, `placed_model_adopted_once`; `status_start_loads_no_model` (instrumented load count 0 across 10 service starts with a receipt); `audio_never_persisted` (scan the agent root and log for a fixture byte signature after 20 captures); `transcript_text_not_logged`; `rss_returns_after_jobs`; `status_watch_emits_only_on_change`; `transcript_matches_in_process` (the §3 fixtures, byte-identical) |
| 2i | Model install (O2) | `InstallModel` and `CancelInstall`: pinned URL and digest, staging, trial load, resume, progress | `install_refuses_digest_mismatch`; `install_resumes_partial`; `install_cancel_leaves_inactive`; `install_requires_local_owner`. All use a local HTTP fixture with no external network |
| 3 | GPUI cutover | `Engine` becomes capture on its own thread plus a `Dictate` stream to the local agent; the `Connecting` phase with its three steps (§2.4) and `Started`; the microphone opens after `Accepted`; capture ID binding; the in-process authorization status and request, and the zero-frame fallback (§2.5); the origin-release observation; the quit drain; `DictationIndicator` entity; status-driven availability through `WatchStatus`; `stt_enabled` live from `HostSettings`; `[STT]` text moves to the indicator; delete the GPUI model path and `Transcriber` use; GPUI `stt` → `gitterm-core/stt-capture` | The existing `S/dictation.rs` tests, ported to a fake agent (origin kept across a focus switch, closed or replaced pane writes nowhere, capture layers respected, Preview refusal, second toggle during transcription, silent, empty and failed results); new: `unavailable_agent_never_opens_microphone` (engine `start` count 0 for stopped, outdated, missing model, `ACTIVE`); `connecting_phase_toggle_focus_close_and_timeout` (in each step: a second toggle aborts, focus change keeps the origin, a closed origin cancels, no `Accepted` in 2 s and no `Started` in 10 s time out; engine `start` count 0 before `Accepted`, stream dropped on its thread after); `indicator_text_per_connecting_step`; `capture_runs_off_ui_thread` (the fake engine records its thread; start and drop on the same non-UI thread); `running_stats_use_pre_resample_samples`; `denied_status_never_opens_device` (Denied and Restricted: engine `start` count 0, settings action shown); `not_determined_requests_before_start` (no `Start` until the fake request answers; a grant then records; a refusal shows the denied text; a toggle during the prompt returns to `Idle`); `muted_or_virtual_device_zero_frames_show_device_text` (Authorized, exact zeros: the fallback text, `Cancel` at stop, no `STALLED`); `unreadable_status_falls_back_to_zero_detection`; `paused_agent_does_not_interrupt_ten_seconds_of_recording`; `agent_restart_mid_recording_replays_the_whole_take`; `device_error_finishes_two_minutes_of_audio`; `closing_origin_during_recording_stops_capture`; `quit_during_capture_cancels_within_1s`; `stt_enabled_follows_host_settings_live` (off: next toggle shows "Dictation off"; an accepted capture finishes; on again: available without restart); `remote_pane_dictates_to_local_loopback` (the fake remote agent gets zero `Dictation` calls; the text reaches the remote composer through the existing path); `restart_transcribing_resend_failure_then_click_inserts_once_in_composer`; `missing_result_automatically_resends_after_deadline`; `closed_destination_releases_kept_take`; `app_quit_releases_kept_take`; `silent_recording_sends_cancel_not_finish`; `auto_stop_at_600s` (simulated clock); `stt_errors_shown_in_indicator`; `pulse_and_progress_render_only_indicator` (render counters); the idle budget assertion from §3 |
| 4a | Recreate directory and resume (W11, implemented) | GPUI sends a separate `Find.RecreateDirectory` request before resuming. The agent matches the request to the current recorded cwd and creates it using a cancellation-aware, symlink-safe directory walk. No workspace-catalog containment applies | `find_recreate_directory_requires_owner_action`; `find_sidebar_review_f4_recreate_managed_worktree_uses_repo_workspace`; `stage7_agent_down_trace` with a planted client mkdir |
| 4b | Unowned client work (P6, P11, B3, implemented) | P6: GPUI asks the agent's PR review action for the checkout and uses its reply. P11: the agent's Claude registry owns external Codex process observation. B3: the PTY emits the URL to the run tab and only the changed visible bottom panel is notified | `pr_review_checkout_is_resolved_by_owner`; `hosted_codex_cards_follow_the_launch_across_bash_and_reattach`; `run_url_uses_pty_event_without_scanning_panes`, `run_url_desktop_source_has_no_pane_scan` and `run_url_change_notifies_only_the_bottom_panel` |
| 5 | Stage 9 floor, Preview, lock and core gating | Raise the local client floor through the Stage 4 mechanism. Delete every `STAGE9-FLOOR` item Stage 8 leaves: **both** Preview compatibility spawns in `S/chat/preview_agent.rs` (P1 `serve --preview-claude <root> <cwd> <uid>` and P2 `serve --addr 127.0.0.1:0`, or Stage 8's recorded literal) and **both** branches that choose them (no agent installed; `Handshake` without `preview_agent_v1`), so Preview shows Stage 8's read-only panel in both cases with no **Start agent**, **Update agent** or **Update now** (P3); and the agent's legacy `ReadFile`/`ListDir` handlers, which the agent now refuses for every caller (only the directory-only picker `ListDir` stays). The client's legacy-shape sender for older remote hosts stays (R1). Keep the reachable shared-guidelines seed in `S/chat/remote.rs` and its three core-allowlist rows under R1. Delete `Lifetime::acquire`'s directory creation and lock; add the agent's single-instance claim and its `ActivateDesktopState` fence (§2.12). Move core's and `gitterm-browser`'s spawn, listen, watch and write entry points and the `notify`, `warp` and `axum` dependencies behind `agent-host` (§4, Structure). **Stage 8 tests changed or replaced:** `legacy_handlers_listed` is replaced by `no_stage9_floor_markers_remain`; `gpui_spawns_only_os_activation` loses its `S/chat/preview_agent.rs` exception (only `S/os_activation.rs` is allowed, and a planted P1 or P2 vector fails it); `preview_runs_bundle_agent` keeps its `PreviewAgent` assertions and drops the compatibility-spawn ones, which the two Preview tests below replace | `stage9_floor_refuses_older_clients` (a fixture client below the floor gets "Update GitTerm"); `preview_without_agent_spawns_nothing` (no agent installed: no child process by descendant sampling, the read-only panel, no Start, Update agent or Update now); `preview_with_pre_stage8_agent_spawns_nothing` (an agent whose `Handshake` lacks `preview_agent_v1`: the same assertions); `legacy_read_shapes_refused_for_every_caller` (with and without `gitterm-stage8: v1`, local owner and shared bearer); `picker_listdir_still_served`; `legacy_shape_sent_only_to_remote_without_content_v1` (R1); `no_stage9_floor_markers_remain` (counts 0); `second_gpui_instance_refused_by_agent`, `gpui_creates_no_lock_file`, `activate_desktop_state_fenced_by_agent` (§2.12); `core_host_entry_points_need_agent_host` (compile probes: each gated function, in both crates, fails to build in a fixture crate without `agent-host`) |
| 6 | Final guard | G1–G4 and the core-side scan in `scripts/check-client-ownership.sh`, called by the local mini gate on every PR and by CI after merge, with negative controls; the G5 two-state rootless run on the mini and CI, checked coverage table, and installed release proof on the mini (capture before launch, signed-image and audit-token tracking, marks, probes, drop detection and run-time cap); the `CLIENT_OWNED` table; the pinned clippy list; the timer allowlist; the inventory test from slice 0 becomes part of the guard | The guard tests themselves; each negative control must fail |
| 7 | Release proof | Run and record §4 "Release proof" 1–6 | (evidence, recorded in the PR) |

Slices 1, 2 and 2i are additive. Slice 3 is the dictation cutover. Slices
4a, 4b and 5 are independent of slice 3 and of each other in content, and
each is a separate PR. Slices 3, 4b and 5 all edit `S/lib.rs` (the
dictation setup, the run-tab poll, the lifetime startup), so no two of them
run at once; 4a can run beside any of them. Slice 6 needs 3, 4a, 4b and 5. Attachments and turn snapshots are Stage 8's (D8, M1),
so no Stage 9 slice touches them.

## 6. Behaviour changes versus v6

1. **Dictation needs the local agent.** If the agent is stopped, outdated,
   unauthenticated or already dictating, the shortcut shows the reason and a
   repair action instead of recording. In v6 dictation worked with no agent.
2. **The model lives in the agent root.** It is copied once from
   `~/.config/gitterm-v6/models`. The 148 MB desktop copy stays as a
   historical file, so disk use doubles until the owner deletes the old copy.
3. **Model problems are visible.** v6 printed a `curl` command to stderr only.
   Missing or incompatible models now show in the mic indicator, with
   **Install speech model** when a download is available.
4. **`[STT]` errors move from stderr to the indicator.** Start failures,
   model and transcription errors, the terminal write failure and the
   silence notes show in the indicator and its tooltip. The detail stays in
   `gpui.stderr.log`.
5. **A 600 s maximum per recording** (O3). v6 was unbounded, and its memory
   grew with the recording.
6. **Link loss triggers replay.** The client retains the audio in memory
   and retries with a new capture ID when the agent is ready.
7. **A stalled agent leaves the microphone running.** The client continues
   keeping the audio through the ten-minute limit.
8. **Microphone permission is explained.** GPUI reads the authorization
   status itself. The first time, it asks for access before recording, and
   the indicator says it is waiting for access. When access is off, nothing
   records, and the indicator says so with **Open settings**. v6 recorded
   silence and printed a stderr note.
9. **Progress while transcribing.** The indicator shows a percentage instead
   of v6's static "…". Cancelling (closing the target pane) stops Whisper
   instead of letting it finish.
10. **The microphone opens after the agent accepts.** From the toggle to the
    first captured sample takes at most 30 ms longer than v6 at p95 (the §3
    bar). Until the first sample the indicator shows "Starting…" rather than
    the recording state. A toggle during that moment cancels, and no audio is
    sent.
11. **Pulse redraws.** The recording pulse no longer redraws the whole window.
12. **Recreate directory & resume** needs the local owner agent. The agent
    revalidates the recorded cwd, refuses symlink components during the
    directory walk, and replies before the desktop resumes.
13. **The Stage 9 floor.** GitTerm builds below the floor are refused by the
    agent ("Update GitTerm"). The legacy `ReadFile` and file-listing shapes
    are refused for every caller, so an older GitTerm on another Mac can no
    longer read this host's files; only the folder picker's directory
    listing stays. In the other direction nothing changes: a Stage 9 GitTerm
    still reads files on an older remote Mac through that Mac's agent (R1).
    **Preview stops working on a Mac with no agent installed, or with an
    agent older than Stage 8.** A Stage 9 Preview never starts its own
    agents. In both cases it shows Stage 8's read-only panel ("Preview needs
    the GitTerm agent. Start it from GitTerm.", with **Show agent log**), and
    it offers no **Start agent**, **Update agent** or **Update now** in any
    state. The fix is to install or update GitTerm itself. With Stage 8,
    Preview started its own bundle's agents in both cases.
14. **URL clicks in the terminal window open through the platform**, not a
    `/usr/bin/open` process (Stage 8 E4). The guard keeps it so.
15. **Notifications no longer spawn `osascript`** (Stage 7 N12, its behaviour
    change 5). The guard keeps it so.
16. **`gpui.stderr.log` stays** as GPUI's one diagnostic file (Stage 8 D9),
    now named in the guard's client-owned table, with the Safe Mode marker.
    GPUI writes no lock file (§2.12).
17. **Bottom run tabs find their URL without a 2 s poll**, and finding it no
    longer redraws the whole window.
18. **`stt_enabled` takes effect live.** Turning dictation off or on in
    settings applies at once, with no restart. v6 read it once at startup. A
    recording already accepted when it is turned off still finishes.
19. **Closing the origin pane during recording stops capture.** The
    microphone closes at once and nothing is sent. v6 kept recording until
    the toggle, transcribed, and then dropped the text because the pane was
    gone.
20. **A second GitTerm process is refused by the agent, not by a lock
    file.** Normal launches still bring the running window forward. A second
    process started directly shows "GitTerm is already running", brings the
    first forward and quits. With the agent down a second process can start
    (v6 refused it with "GitTerm state root is already in use"). It can do
    nothing without the agent, and it is refused once the agent is back.
21. **A slow microphone is not a stall.** A device that takes several
    seconds to start (a Bluetooth headset switching profile) shows
    "Starting…" for up to 10 s, then "Microphone didn't start · retry".
    `STALLED` applies only after audio has started and then stops for 3 s.
    v6 had no timeout and blocked the UI thread during the open.
22. **A muted or silent device is named.** When the device delivers exact
    silence (a hardware mute, or a virtual device with nothing playing into
    it), the indicator says "No sound from ‹device› · it may be muted, or a
    virtual device with nothing playing into it". v6 printed a generic
    stderr note about microphone permission.

## 7. Decisions

| # | Decision | Recommendation or outcome | Who |
|---|---|---|---|
| O1 | Keep the Whisper model loaded between utterances | **No, load per request** (v6 GPUI parity, and inside the latency bar). Residency would be a cache: about the model's working set held for the life of the agent, plus an invalidation rule tied to the receipt digest. The repo rules need an explicit request and review for that. Revisit only if slice 0 shows the load dominates short utterances | Coordinator |
| O2 | An agent-side **Install speech model** action | **decided 2026-12-14**. Only on a click, local owner only, with the pinned URL and SHA-256 digest, resumable and cancellable | Owner |
| O3 | Maximum recording length | **decided 2026-12-14**. 600 s (38.4 MB of f32). At the limit, stop and deliver the text of the recording | Owner |
| O4 | `stt_model_path` | **Keep it ignored, as v6 is**, and keep round-tripping it (Stage 4). Honouring it now would change which model loads | Coordinator |
| O5 | Transfer acceptance | **Format check plus trial load. Record the digest; do not require the known one.** A custom Whisper model at the v6 path keeps working. Install alone pins the digest | Coordinator |
| O6 | Preview's agent | *Decided:* follow Stage 8's local-owner `PreviewAgent` stream (D11). Stage 9 deletes both `STAGE9-FLOOR` compatibility spawns (P1, P2), both branches that choose them, and the legacy read handlers (slice 5) | Coordinator, decided |
| O7 | Client runtime files and calls | *Decided:* The client keeps the scoped launchctl call, `gpui.stderr.log` (W1), the Safe Mode marker (W2), the presentation outbox (W15), and the startup retry marker (W16). The recovery marker follows Stage 8 W6 (Stage 6). The agent owns the instance lock (C9) | Coordinator, decided |
| O8 | A time-window STT quota | **None.** Only the host's own owner is admitted, and one capture runs at a time | Coordinator |
| O9 | Run eslogger on the mini for G5 | **decided 2026-12-14**. The mini only. Grant Full Disk Access to the gate terminal and add a passwordless sudoers entry limited to `/usr/bin/eslogger` using `visudo`. Both grants can be removed afterwards. The per-gate and CI check is rootless | Owner (one-time action) |
| O11 | If the latency bar fails only under launchd | **Measure first; do not pre-empt.** If it fails, the options are a lower Whisper thread count, or `ProcessType` in the plist the installer writes (`Interactive` lifts launchd's limits for the whole agent, so it needs the owner). Slice 0's numbers decide | Coordinator; owner if `ProcessType` |
| C1 | Attachments | *Decided:* Stage 8 D8. The agent's `PrepareImage` keeps `sips`, so output bytes match v6. Former slice 5a and O10 are deleted | Coordinator, decided |
| C2 | Turn snapshots | *Decided:* Stage 8 M1. Former slice 5b's snapshot part is deleted | Coordinator, decided |
| C3 | Recreate directory | *Decided:* keep today's behaviour: any recorded cwd is recreated, and the agent does the create. No new catalog containment | Coordinator, decided |
| C4 | Dictation concurrency | *Decided:* concurrency 1 with `ALREADY_ACTIVE`; no queue, no `BUSY`, no `QUEUED` | Coordinator, decided |
| C5 | Sample format | *Decided:* f32 frames (about 64 kB/s over loopback), so transcripts can match v6 exactly. The former "PCM16 on the wire" behaviour change is deleted | Coordinator, decided |
| C6 | Model trial load | *Decided:* only at transfer, install or adoption. Adoption of an existing model file counts as an install, because it is a one-time copy (§2.7 step 7). These three are the only triggers. The receipt is trusted afterwards; no load at service start | Coordinator, decided |
| C7 | G5 authority | *Revised 2026-12-27:* run the same rootless two-state check for every gate and in CI. Endpoint Security runs only on the mini for installed release proof with a 90-minute cap. The coordinator acts on failures. O9 stays the owner's | Coordinator, decided |
| C8 | Guard structure | *Decided:* the spawn, listen, watch and write entry points of core and `gitterm-browser` go behind their `agent-host` features. G1 checks features and edges, not crate presence. The core-side scan pins what stays outside. G4 checks the GPUI binary's watched imports on every PR against a reviewed allowlist | Coordinator, decided |
| C9 | Single-instance lock | *Decided:* the agent owns the lifetime lock. Its jobs go to 1(b), Stage 4, Stage 6 and the agent (W3, §2.12): the agent refuses a second local-owner GPUI session per root, and LaunchServices keeps handling normal relaunches. User-visible differences are in §6.20 | Coordinator, decided |
| C10 | Legacy read shape to older remote hosts | *Decided:* keep v6 behaviour. A Stage 9 client still sends the legacy shape to a remote host whose agent lacks `content_v1`; that agent does the read (R1). Only the agent's legacy handlers are deleted | Coordinator, decided |
| C11 | Preview below the floor | *Decided:* with no agent installed, or an agent older than Stage 8, Preview shows Stage 8's read-only panel, with no **Start agent**, **Update agent** or **Update now** in any state. Preview stops working on such a Mac (§6.13) | Coordinator, decided |
| C12 | G5 dictation scenario | *Decided:* release proof only, on the mini, with audio played into a muted or loopback output that slice 0 names. Never on the laptop. The checked G5 table assigns headless trace and installed release evidence | Coordinator, decided |
| C13 | Where G1–G4 run | *Decided:* CI runs only after merge, so G1–G4 and the core-side scan run in the local mini gate on every PR. CI repeats them after merge | Coordinator, decided |

Skipped as out of scope:

- streaming phone audio (IPHONE-DICTATION chose the OS recognizer);
- languages other than English and models other than `base.en` (v6 has
  neither);
- partial or live transcripts while speaking;
- keeping the model resident (O1);
- removing the agent's embedded microphone string (ICED-RETIRE-SCOPE keeps
  it);
- changing presentation loops that have an owner or a reason (T2's 30 ms
  cover sync is only measured and reported).
