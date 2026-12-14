# TRU-150 · Stage 9 implementation: agent speech-to-text and the final client guard

**Implementation plan, revision 2 (plan only).**

Revision 2 answers the plan review (PROCEED WITH CHANGES) and the
coordinator's decisions (§7, marked *decided*). It follows the revised
Stage 8 plan (`f0751707`) wherever Stage 8 now places a row. Attachments,
turn snapshots and Preview's normal start move to Stage 8. The inventory now
scans `gpui/src/` as well as `gpui/crates/`, and it covers spawns and writes
made through core wrappers, listeners, loops, threads, runtime builders and
file watchers. Dictation streams f32 frames, runs one capture at a time and
has no queue. The phase between the toggle and `Accepted` is defined, and so
are the microphone permission prompt and denial. The final guard gates
core's host entry points behind `agent-host`. G1 tells "absent" from an error,
G2 has the full symbol list and rejects broad allows, G4 checks the GPUI
binary's imports on every PR, and G5 runs eslogger before merge. Slice 0 has
an inventory test that fails on an unowned row. The slices are re-derived
from the corrected inventory.

The source of record is "Stage 9 · Agent speech-to-text and final client
guard" in the agent-only master plan (`AGENT-ONLY-master-plan.md` at
`dcf7b315`), with its Principal model, Store handoff, Done checklist §1–5
and Release proof. This plan also builds on:

- the Stage 4 plan (`ff08f78a`), which imports `stt_enabled` (keeping field
  presence) and `stt_model_path` into the host settings snapshot and leaves
  STT consumption to this stage. Its local client floor (`stage4-floor.json`,
  "every handoff raises the local client floor") is the mechanism the
  Stage 9 floor uses;
- the Stage 8 plan, revision 2 (`f0751707`): `PrepareImage` (D8), agent
  turn-snapshot maintenance (M1, D10), `S/os_activation.rs` (D1, §3.3), the
  local-owner `PreviewAgent` stream (D11, §3.6), `gpui.stderr.log` kept (D9),
  the Safe Mode marker kept (W7), the recovery marker given to Stage 6 (W6),
  and the `STAGE9-FLOOR` markers its guard counts (§5.6);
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
    compatibility spawn and the legacy `ReadFile`/`ListDir` handlers.
    Preview has no service label of its own: Stage 8 runs it as a child of
    the local agent;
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
| D2 | `C/dictation.rs:35-56` (`downmix_f32`, `downmix_i16`), `:58-79` (`resample`, linear, whole buffer), `:17-33` (`audio_stats`), `:82-86` (`should_transcribe`: 0.25 s minimum, near-silence by RMS and peak), `:90-114` (`recording_diagnostics`) | Framing and the silence filter. Resampling runs inside `Transcriber::transcribe` on the inference thread | **Client.** Downmix is kept. The resampler becomes incremental and runs per chunk, with output bitwise equal to `resample`. Samples stay f32 on the wire (decided). Statistics become running sums, so the filter needs no whole buffer |
| D3 | `S/dictation.rs:48-67` (`CoreEngine::stop`): model path `desktop_config_dir()/models/ggml-base.en.bin` (`:58-60`), then `Transcriber::load` and `transcribe` in one background job (`:62-65`) | GPUI loads the 148 MB model **on every utterance** and runs Whisper in-process on the GPUI background executor. `stt_model_path` is ignored | **Agent.** Removed from GPUI |
| D4 | `C/dictation.rs:240-308` (`Transcriber`): `load` (`:245-268`, missing-model text with a `curl` command `:246-254`); `transcribe` (`:270-307`, greedy, `language=en`, `no_speech_thold 0.6`, thread count left at whisper.cpp's default `min(4, hardware_concurrency)`) | Model load and inference | **Agent**, behind the new core feature `stt-inference`. Parameters are unchanged; the thread count is set explicitly to the same value (§3) |
| D5 | none | No install. A missing model surfaces only as the stderr `curl` hint (D4). There is no UI | Agent model status (§2.6), with an Install action if decided (§7, O2) |
| D6 | `src/config_import.rs:55` (`("models", Plan::Copy)`) | The V5 first-launch import copied `models/` into the desktop root. That copy is the only model source on an upgraded Mac | One-time verified transfer into the agent root (§2.7). The source stays historical |
| D7 | `C/settings.rs:220,683-686,710-712` (`stt_enabled` defaults to true; `stt_model_path`); `S/lib.rs:887-888` (`Dictation::new(settings.stt_enabled)`, read once at startup) | Enable flag read once. Path never read | Agent reads both from the Stage 4 `HostSettings` snapshot. GPUI follows `stt_enabled` through `HostSettings.Watch` |
| D8 | `S/dictation.rs:70-131` (`Origin`, `Phase`, `toggle`); `:134-152` (`dictation_origin`); `:236-257` (`dictation_target` rejects a closed, switched or replaced pane) | Destination binding by pane and view entity | **Client**, unchanged. A capture ID and a `Connecting` phase are added (§2.4) |
| D9 | `S/dictation.rs:193-235` (`finish_dictation`): chat `insert_dictation` (`CH/view.rs:588-596`, `CH/composer.rs:371`) with focus only if still active; terminal raw bytes (`C/dictation.rs:9-11`) unless `pty_blocked` | Insertion | **Client**, unchanged |
| D10 | `S/dictation.rs:173-190` (500 ms pulse calls `cx.notify()` on `Shell`); `:261-283` (indicator); `S/lib.rs:3945` (`mic:` in the workspace bar) | Each pulse re-renders the whole `Shell` view | A separate indicator entity. Pulse and progress notify only that entity (§3) |
| D11 | `S/dictation.rs:153-157` (Preview refuses dictation); `S/lib.rs:5244-5246` (`IcedStt` menu context); `:5428-5430` (`SttToggle`); `S/app_menus.rs:62,232-233,872` | Entry points | Unchanged. Availability also follows agent status (§2.11) |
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
calls a core function that does** (`git_status::git_command`,
`attention_notifications::post_notification_script`, `preview::WriterLease`,
`gh_identity`, `editor::launch_command`, `log_server`, `task_mcp`,
`browser_mcp`, `codex_exec`, `turn_snapshots`, `atomic_file`, `merge_plan`).

Every row names an owner: an earlier stage plan (as Stage 8 revision 2 now
places it), **client-owned** (allowed, with the reason that goes into the
guard's table), or **Stage 9** with its slice.

**Processes**

| ID | Where | What | Owner |
|---|---|---|---|
| P1 | `G/macos.rs:27-28` | `/usr/bin/open -- <url>` on a thread for URL clicks in the terminal window | Stage 8 E4 (`cx.open_url`) |
| P2 | `S/agent_lifecycle.rs:148,170,202` | version probe, installer, `launchctl` | Stage 8 G4, G5 deleted; G6 becomes `S/os_activation.rs`: **client-owned**, `/bin/launchctl` `print`/`bootstrap`/`kickstart` only, within Stage 8 §3.3 |
| P3 | `S/chat/preview_agent.rs:162-170` (`serve --preview-claude`, `kill_on_drop`) | Preview agent child | Stage 8 D11 moves Preview's normal start to the local agent's `PreviewAgent`. The compatibility spawn it keeps carries `STAGE9-FLOOR` → **Stage 9 slice 5** deletes it |
| P4 | `S/git_view.rs:916-920` → `C/git_status.rs:11-12` (`git_command` = `Command::new("git")`) | git for worktrees, branches and status | Stage 7 G8–G11 |
| P5 | `S/notifications.rs:486` → `C/attention_notifications.rs:146-160` | `osascript -e 'display notification …'` on a thread, one process per notice | Stage 7 N1 and N12 (`UNUserNotificationCenter` in process, its D8) |
| P6 | `S/work_sidebar.rs:2448` → `C/gh_identity.rs:215-216` | `repository_slug_for` spawns **`git`** (not `gh`) to read the origin remote, inside the PR review checkout job | **Stage 9 slice 4b.** No stage plan names it. The agent resolves the review checkout in its PR review action and returns the directory |
| P7 | `S/task_host_runs.rs:875` | delegation guard `git` | 1(b) (Stage 8 E7) |
| P8 | `S/chat/provider.rs:295,738`, `S/workspace_navigation.rs:304-334`, `T/pty.rs:53-62` | app-hosted providers and PTYs | 1(a–d). `T/pty.rs` only under `test-local-pty` (`T/lib.rs:12-13`); G1 keeps that feature out of the shipped graph |
| P9 | `S/content/actions.rs:170-191` → `C/editor.rs:82-110` | **Open in editor** | Stage 8 E1 (`OpenInEditor`) |
| P10 | `CH/view/attachments.rs:84-91,226-262` | `/usr/bin/sips`, `/usr/bin/base64`, scratch files | Stage 8 W3, D8 (`PrepareImage` keeps `sips`; decided) |
| P11 | `S/chat/external.rs:10-45` | 5 s process-tree observation of a local chat's PID (`codex_exec::Libproc`, `runtime.local_pid()`) for codex-exec runs | **Stage 9 slice 4b.** After 1(a) a local chat has no client PID, so it is expected to be dead. Slice 0 checks; deleted, or moved to the agent's chat runtime if reachable |

**Writes**

| ID | Where | What | Owner |
|---|---|---|---|
| W1 | `G/stderr_log.rs:36-81` (`create_dir_all`, `remove_file` and `rename` for rotation, append open 0600, `set_permissions`) | GPUI's own `gpui.stderr.log` | **Client-owned** (Stage 8 W4, D9) |
| W2 | `S/safe_mode.rs:33-56` | Safe Mode launch marker `startup-launch` | **Client-owned** (Stage 8 W7) |
| W3 | `S/lifetime.rs:70-79` | client single-instance lock on the GPUI root (Stage 4 keeps it as the GPUI root fence) | **Client-owned** |
| W4 | `S/lifetime.rs:143-196` | recovery marker `.gpui-shutdown-pending` | Stage 6 (Stage 8 W6). **Not an exception** (decided) |
| W5 | `S/preview.rs:138-145` (writer thread) → `C/preview.rs:400` (`WriterLease::replace_layout`) | Preview layout writer | Stage 4 I11 (no layout writer in GPUI) |
| W6 | `S/chat/lease.rs:18-28` (used by `S/chat/provider.rs:242`) | Preview provider `.writer` lease | 1(a), with the GPUI provider |
| W7 | `S/task_host.rs:309-326,2406`; `S/task_host_launch.rs:2440-2485` | task seed copy, instance directory, brief docs | 1(b) (Stage 8 W8, W9) and Stage 5 |
| W8 | `S/view_preferences.rs:25`, `S/lib.rs:2090`, `S/chat/controls.rs:237`, `S/live.rs:25-26`, `S/work_background.rs:402-404`, `S/content/session.rs:563-574` | settings, `live-source.json`, Work focus, viewed marks | Stage 4 (S, I, W rows; Stage 8 W5) |
| W9 | `S/pr_live.rs:929-933`, `S/task_host_mirror.rs:994` | merge plan writes | Stage 6 |
| W10 | `S/content/actions.rs:94-123,225-267` | **Open in browser** temporary HTML | Stage 8 W1, W2 |
| W11 | `S/sessions.rs:3210-3226` | **Recreate directory & resume** runs `create_dir_all` on the recorded cwd | **Stage 9 slice 4a.** The agent does the create; any recorded cwd, as today (decided) |
| W12 | `S/workspace_config.rs:2386-2389,2420-2445` | `save_live_workspace_for` removes a folder created for an unsaved workspace | Stage 3 residue. Slice 0 checks reachability; if reachable it is a Stage 3 gap |
| W13 | `S/chat/resume.rs:330-363` → `S/chat.rs:2406-2414` | `ShutdownCommand::Persist` waits on a `DesktopStore` receipt on an `IngressPoll` loop | Stage 3 (catalog tab writes) and Stage 4 I11 (desktop store drain). The wait goes with the write |
| W14 | `S/remote_shell.rs:1616-1626` | 1.5 s debounce, then `save_remote_tabs_on_quit` | Stage 3/4 I10 (tab edits through the catalog). Slice 0 confirms it is a catalog request. The one-shot debounce is presentation (row T5) |

**Listeners**

| ID | Where | What | Owner |
|---|---|---|---|
| L1 | `S/task_host.rs:836-846` | log server (`log_server::start_server`, `start_server_on`) | Stage 8 L1 |
| L2 | `S/task_host.rs:787,809` | task and browser MCP backends | 1(b), Stage 6 slice 7 (Stage 8 L5) |
| L3 | `S/task_host_mirror.rs:505,609` (`task_mcp::prepare_on`, `browser_mcp::prepare_scoped`) | mirror re-hosting, `cfg(test)` today | 1(b), Stage 6 slice 7 (Stage 8 L6). The guard fails if either leaves `cfg(test)` |

**Loops, timers and threads that do background work**

| ID | Where | What | Owner |
|---|---|---|---|
| B1 | `S/lib.rs:944-975` (5 s, `chrome_cache::AGE_INTERVAL`) | one tick that calls: worktree presence, `chrome.tick` (waiting-age labels), chats overview, task rail worktrees, PR auto-tell, shown issue titles, git visibility and Git sidebar worktrees, Work overview | Per call: worktree presence and task rail Stage 7 G9; chats overview Stage 7 `Find.WatchOverview`; PR auto-tell Stage 6 P6; issue titles Stage 4 T2; git visibility and worktrees Stage 7 G8; Work overview Stage 7 G14. `chrome.tick` is presentation (T6). After those stages the tick is the waiting-age clock only |
| B2 | `S/lib.rs:994-1011` (15 s) | `refresh_repo_snapshot_in_background`, `refresh_saved_facts` | Stage 7 (G1 clock deleted; M6 saved facts) |
| B3 | `S/lib.rs:4784-4803` (2 s) | run-tab URL poll: while any bottom run tab has no detected URL, notifies the whole `Shell` every 2 s | **Stage 9 slice 4b.** No stage plan names it. Detection runs on the run tab's terminal output change and notifies the bottom panel only |
| B4 | `S/pr_live.rs:232-289` (5 s worker jobs, publish refresh) | PR watch loops | `cfg(test)` fixture only at this pin (`:231`); production PR state comes through the Stage 6 mirror (P5). The guard fails if they leave `cfg(test)` |
| B5 | `S/work_background.rs:86-110` (5 s) | Work notes jobs | Stage 4 W2 |
| B6 | `S/task_host.rs:1093-1125` (delivery poll, 250 ms worker tick) | GPUI task host | 1(b), Stage 6 D5 |
| B7 | `S/task_host_agent.rs:102-212` (100 ms catalog wait, 15 s ready deadline, `IngressPoll`, 1–30 s backoff) | the GPUI task host's link to the agent | 1(b), Stage 6 B6 |
| B8 | `S/task_host_mirror.rs:133-148,196-402,447-475` | mirror `IngressPoll` loops | Stage 7 M7, M8 |
| B9 | `S/view_preferences.rs:264-272` (15 s) | terminal log export | Stage 8 L3 |
| B10 | `S/agent_lifecycle.rs:376-445` (5 s, `:434`) | lifecycle probe loop | Stage 8 G2 |
| B11 | `S/chat/background.rs:119-130,200-212` | turn-snapshot sweep | Stage 8 M1 (decided) |
| B12 | `S/browser.rs:575-590` (1 s) | managed browser refresh | Stage 6 |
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
a GPUI watcher today. Slice 5 moves `notify` and `find_watch` behind
`agent-host`; G1, G2 and G4 then check that no watcher reaches GPUI.

Checked against Done checklist §1–5: every row of §1 (process hosting), §3
(writes), §4 (background) and §5 (creation) maps to an earlier stage, a
client-owned row, or a Stage 9 slice above. The §2 switches are removed by
their stages. This stage adds the STT row of §1 and the dictation part of
"Feature and behavior settings".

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
| `Dictate(stream DictationClient) → stream DictationServer` | Client messages: `Start{capture_id, encoding, sample_rate, channels, language}`, `Audio{seq, data}`, `Finish{samples}`, `Cancel{}`. Server messages: `Accepted{capture_id, limits}`, `Progress{phase: RECEIVING / TRANSCRIBING, received_ms, percent}`, `Result{capture_id, text}`, `Failed{code, message}` |
| `InstallModel{request_id}` → receipt; `CancelInstall` | Only if the owner approves O2. Local owner only |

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
  stream is gone has its buffer and result dropped. Nothing is retried,
  because audio is not kept anywhere for a retry.
- `seq` must increase by exactly 1. `data` must have a length that is a
  multiple of 4 and no larger than `max_frame_bytes`. A violation fails the
  capture with `INVALID_AUDIO`.

### 2.3 Audio framing and limits

- **Client framing.** The capture thread downmixes (D2), resamples
  incrementally to 16 kHz and sends a frame every 100 ms (1,600 f32 samples,
  6,400 bytes, little-endian). The cpal callback only pushes into a bounded
  channel of 20 frames (2 s). A sender task on the GPUI background executor
  writes frames to the stream. If the channel is full for 2 s of audio, the
  agent or link has stalled: capture stops, the client sends `Cancel` and the
  indicator shows "Dictation stalled · retry" (§6).
- **Wire format (decided).** Mono, 16 kHz, **f32**: 64 kB per captured
  second over loopback. The samples Whisper receives are bit-for-bit the ones
  v6 passed to `state.full` (the incremental resampler is bitwise equal to
  `resample`), so transcripts can match v6 exactly. `max_frame_bytes` =
  32,000 (0.5 s).
- **Duration.** `max_duration_ms` = 300,000 (19.2 MB of f32; O3). The client
  stops capture at the limit and sends `Finish`. The agent refuses bytes past
  the limit with `TOO_LONG`. v6 has no limit (§6).
- **Silence filter.** At stop the client applies `should_transcribe` to its
  running statistics, with the exact v6 thresholds (`C/dictation.rs:13-15`).
  A recording that fails the filter sends `Cancel`, not `Finish`, so the agent
  never runs inference on it. `recording_diagnostics` keeps its text, in
  `gpui.stderr.log`; the indicator shows the short reason (§2.5).
- **Transient audio.** The agent holds frames in one `Vec<f32>` per capture,
  in memory, and passes it to Whisper without a copy. Audio is never written
  to disk, logs, transcripts, receipts or retry payloads. Agent logs record
  `capture_id`, duration, byte count, phase timings and outcome only, never
  audio bytes and never the transcript text.

### 2.4 Client phases, from toggle to insertion

`Phase` (D8) gains `Connecting{capture_id, origin}` between `Idle` and
`Recording`. The origin is bound at the toggle, as v6 binds it at start.

| Event | In `Connecting` | In `Recording` | In `Transcribing` |
|---|---|---|---|
| Toggle (shortcut or menu) | Abort: close the stream (sending `Cancel` if `Start` was sent), back to `Idle`. No microphone was opened | Stop: `Finish` or, below the silence filter, `Cancel` (v6 semantics) | As v6: ignored while transcribing |
| Focus moves to another pane or view | Nothing. The origin stays bound | Nothing (v6) | Nothing (v6) |
| Origin pane closed, switched or replaced (`dictation_target` fails) | Abort as above. When `Accepted` arrives the client checks `dictation_target` again and sends `Cancel` instead of opening the microphone | Stop capture, `Cancel`, discard | `Cancel`; the agent aborts Whisper (§2.5) |
| No `Accepted` within 2 s of `Start` (client timeout) | Close the stream; indicator "Agent didn't answer · retry". No microphone opened | — | — |
| `Failed{…}` | Indicator shows the reason (§2.11), back to `Idle` | Stop capture, discard, show reason | Show reason |
| Link lost | As the timeout | §2.11 | §2.11 |

**Where cpal runs.** v6 starts and stops the cpal stream on the UI thread
(D1), because a stream must be stopped and dropped on the thread that started
it. Stage 9 gives each capture one named thread (`gpui-dictation-capture`,
`std::thread::Builder`) that builds, plays, stops and drops the stream. The
UI thread sends it `Stop` and receives `Started`, `Failed` or `Ended`. The
device open, which can block, and the first-start permission prompt (§2.5)
then never block the UI thread. The thread exists only while a capture
runs. It is a T7 allowlist row.

**Insertion binding.** `Result` carries `capture_id`. The client inserts only
if the phase is still `Transcribing` with that ID and `dictation_target` still
matches (D8). A duplicate or late result is dropped. Insertion keeps v6
semantics (D9). Submission still needs its own action.

### 2.5 Microphone permission, progress and cancel

**Permission (macOS TCC).** GPUI holds the microphone permission (D13). The
first time it opens an input stream, macOS shows the permission prompt. While
the prompt is up, and for as long as access is denied, CoreAudio delivers
**digital-silence frames** (every sample 0.0) instead of an error. Slice 0
confirms this on the gate machine with a Preview bundle identifier reset with
`tccutil reset Microphone <preview bundle id>`, never the installed app's.

- **Frames still flow**, so the agent's 3 s `STALLED` rule does not fire and
  the capture runs normally. `STALLED` means the callback stopped (device
  removed) or the link stalled, never denial.
- **While samples are exactly 0.0 for more than 1 s**, the indicator shows
  "Waiting for microphone access". When non-zero audio arrives (the user
  granted access during the prompt), it returns to the normal recording
  state, and the capture continues. Speech after the grant is transcribed.
- **Denied.** All frames are exactly 0.0, so at stop the silence filter
  fails (peak 0.0 < `MIN_PEAK`) and the client sends `Cancel`. The indicator
  shows "No microphone input · check Privacy & Security › Microphone" with
  an **Open settings** action (`cx.open_url` on the System Settings
  microphone pane). v6 printed only the stderr note at `C/dictation.rs:109`.
- **A quiet but allowed microphone** is never exactly 0.0 (noise floor), so
  it gets v6's near-silence `Cancel` with the plain "Nothing heard" reason.
- **cpal open failure** (no device, device busy): the capture thread reports
  `Failed`; the client sends `Cancel`; the indicator shows "Microphone
  unavailable".

**Progress.** `Progress{RECEIVING}` is sent at most once per second during
capture. `TRANSCRIBING{percent}` comes from whisper-rs 0.15.1
`FullParams::set_progress_callback_safe` (present in the locked crate,
`whisper_params.rs:571`), sent in 10 % steps only.

**Cancel.** A client `Cancel`, a dropped stream or a closed destination has
two cases:

- **receiving:** the buffer is freed;
- **transcribing:** an abort flag is set and checked by
  `set_abort_callback_safe` (`whisper_params.rs:617`), so Whisper stops
  within one decoder step and the result is discarded. The test counts
  abort-callback hits.

**Stalls.** During `RECEIVING`, no `Audio` for 3 s fails the capture with
`STALLED`. After `Finish`, the client waits for `Result` for up to the
measured inference p99 at that length plus 10 s (slice 0 fixes the
constants), then cancels with "Dictation timed out · retry".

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
  `detail` names the agent-root path. If O2 is approved, the client offers
  **Install speech model**.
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
   match the receipt (the owner placed or replaced it) is verified once like
   a transfer (steps 3–4 on the file in place) and gets a new receipt with
   `origin: placed`. Until then the status is `PREPARING`.

**Model install (owner decision O2).** If approved, `InstallModel` downloads
the pinned upstream URL, the same one v6's error text prints
(`C/dictation.rs:252`), into the staging name. It checks the pinned digest and
the format, trial-loads, then activates as above with `origin: install`. It
is resumable, cancellable and local owner only. It runs only when the owner
clicks, never automatically.

### 2.8 Quotas

| Bound | Value | On violation |
|---|---|---|
| Principal | local owner on loopback only | `PermissionDenied` |
| Captures per host | 1 active, from `Start` to its outcome; no queue (decided) | `ALREADY_ACTIVE`, before the microphone opens |
| Inference | on one dedicated blocking thread, never the tonic runtime; Whisper's own worker count fixed (§3) | — |
| Capture duration and bytes | 300 s, 19,200,000 bytes | `TOO_LONG` |
| Frame size | 32,000 bytes, a multiple of 4 | `INVALID_AUDIO` |
| Rate | `received_ms ≤ elapsed_since_Accepted + 2,000 ms` | `INVALID_AUDIO`. This stops a client pushing faster than real time |
| Start and stall | `Start` within 2 s; no 3 s gap while receiving | `InvalidArgument`, `STALLED` |

There is no time-window quota, because the only admitted principal is the
host's own owner and only one capture runs at a time (O8).

### 2.9 What stays in the client

The client keeps microphone permission (its bundle string, D13), device
selection and capture (D1, on its capture thread), framing and the silence
filter (D2, §2.3), destination binding (D8), insertion (D9), the indicator,
and the `SttToggle` shortcut and menu (D10, D11). It holds no model, path or
inference code, and no audio after a frame is sent.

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
- If the link is lost mid-capture, the client stops cpal, discards its frames
  and shows "Dictation interrupted · retry". After reconnect a new deliberate
  recording is needed. The original origin is not reused.
- If the link is lost while transcribing, the agent drops the job because the
  stream is gone. The client returns to idle with the same retry message.

## 3. R4: bounded processing, latency and memory

**Cost per event at real size** (70 panes, about 40 workspaces, a 10,000-event
chat):

| Path | Work | Fan-out |
|---|---|---|
| Chat or terminal event | Zero dictation work | 0 |
| Idle, dictation enabled | No STT timers, threads or waits. One `WatchStatus` stream per installation, silent until a state change | 0 renders |
| Captured audio | Per cpal callback, on the capture thread: downmix, resample and one bounded channel push, O(samples). Per 100 ms: one 6.4 kB gRPC message over loopback. Agent: one `Vec` append | 0 renders per frame |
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
at 3, 10, 30, 60 and 300 s, with known text. No audio is committed, because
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
  - `Start` → `Accepted` ≤ 20 ms p95, because the microphone opens after it
    and a slow `Accepted` would clip the first word;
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

- **Client:** at most 2 s of frames queued (128 kB), plus cpal's own buffer.
  The v6 whole-recording f32 buffer goes: 57.6 MB at 300 s and 48 kHz today
  becomes about 0 MB. The silence statistics are three running numbers.
- **Agent:** one capture at a time: at most 19.2 MB of f32, passed to Whisper
  without a copy, plus the model and Whisper state (slice 0 measures peak
  RSS). No queued buffers.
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

These checks run in CI unless marked gate machine. Each has a negative control
that proves it detects a violation.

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
entry points, `find_watch`, and the `notify`, `warp` and `axum`
dependencies, which move from `runtime` to `agent-host`. GPUI then cannot
call them without enabling `agent-host`, and G1 proves it does not. G2 covers
calls written directly in GPUI, and G4 the linked result.

**G1 · Dependency graph** (`scripts/check-client-ownership.sh`, a CI step on
macOS):

- `cargo tree -i` cannot be used: on this lockfile, a package that is absent
  from the selected graph and a name that does not exist both exit 101 with
  "package ID specification … did not match any packages", the same code as
  a real failure (checked on `9a312379`). G1 therefore runs the **whole**
  graph and searches it:
  `scripts/cargo.sh tree --manifest-path gpui/Cargo.toml --workspace --locked --features stt -e normal,build --prefix none -f '{p}|{f}'`.
  The command must exit 0 and its output must contain the `gitterm-gpui`
  package line (a sanity check that the graph was printed). Any other exit
  fails G1 as an error, distinct from a violation.
- The output has no `whisper-rs`, `whisper-rs-sys`, `notify`, `warp` or
  `axum` line, and the `gitterm-core` line's feature list has none of
  `agent-host`, `claude-native-host`, `acp-host`, `legacy-iced-host` or
  `stt-inference`. The GPUI dev-dependencies enable some of these for tests;
  `-e normal,build` excludes them (checked: today the line shows
  `codex-trust,default,runtime`).
- The `gitterm-terminal` line has no `test-local-pty` (P8).
- The same full-graph search for `-p gitterm-mobile` finds no `cpal` or
  `whisper-rs`.
- **Negative controls:** a fixture manifest with `gitterm-core/agent-host`
  enabled, and one with `stt-inference`, must each fail as a violation; a
  manifest path that does not exist must fail as an error.

**G2 · Disallowed calls in shipped GPUI code.** This check is aware of cfg and
resolves paths. Put `gpui/ownership-guard/clippy.toml` outside the default
lookup, so normal `--all-targets` Clippy and tests are unaffected. CI runs:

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
    `libc::execvp`;
  - providers (PI-CHATS): the provider and launch entry points in
    `gitterm_core::harness::local_launch`, `gitterm_core::harness::claude`,
    `gitterm_core::codex_runner`, `gitterm_core::codex_exec`, and the Pi
    launch entry point;
  - files (std): `std::fs::write`, `std::fs::File::create`,
    `std::fs::File::create_new`, `std::fs::File::options`,
    `std::fs::File::set_permissions`,
    `std::fs::OpenOptions::{write, append, create, create_new, truncate}`,
    `std::fs::{create_dir, create_dir_all, rename, copy, hard_link, set_permissions, remove_file, remove_dir, remove_dir_all}`,
    `std::os::unix::fs::symlink`, `libc::open`, `libc::openat`;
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
    `tokio::net::UnixListener::bind`, `warp::serve`, `axum::serve`,
    `gitterm_core::log_server::start_server`,
    `gitterm_core::log_server::start_server_on`;
  - watchers: `notify::recommended_watcher`,
    `notify::RecommendedWatcher::new`, `notify::PollWatcher::new`;
  - STT: `gitterm_core::dictation::Transcriber::load`,
    `gitterm_core::dictation::transcribe`;
  - every writer, launcher and timer symbol already listed by the 1(b), 3, 4,
    6, 7 and 8 guards, so one list covers them all.
- **`disallowed-types`:** `whisper_rs::WhisperContext`,
  `std::process::Command`, `tokio::process::Command`, `std::net::TcpListener`,
  `std::net::UdpSocket`, `tokio::fs::File`, `tempfile::NamedTempFile`,
  `tempfile::TempDir`.
- **The list is pinned.** `client_ownership_clippy_list_is_complete` parses
  `gpui/ownership-guard/clippy.toml` and fails unless it contains every path
  above plus the earlier guards' lists, held as a constant in the test.
  Deleting an entry fails the test.
- **Timers, threads, runtimes and watchers.** A source check in the
  `workspace_catalog_guard.rs` style, over `gpui/src` and `gpui/crates`
  production code, finds: `.timer(`, `tokio::time::{sleep, interval, timeout, timeout_at}`,
  `std::thread::spawn`, `std::thread::Builder`, `tokio::runtime::Builder`,
  any `loop` inside a `cx.spawn` or `cx.spawn_in` closure, and any watcher
  constructor or `FSEventStreamCreate`. Each site must be a row of the
  allowlist (the T rows of §1.2, keyed by file, enclosing function and
  pattern), with its reason. A row with no site fails too.
- **Exceptions.** The only accepted form is
  `#[allow(clippy::disallowed_methods, reason = "client-owned: <row>")]` (or
  `disallowed_types`) directly on a function or a statement.
  `tests/client_ownership_guard.rs` lists every such attribute and fails on
  any whose row is not in its reviewed `CLIENT_OWNED` table (file, symbol,
  reason). The initial table is: `S/os_activation.rs` (`/bin/launchctl`,
  `print`/`bootstrap`/`kickstart` only, Stage 8 §3.3), `G/stderr_log.rs`
  (W1), the Safe Mode marker in `S/safe_mode.rs` (W2) and the single-instance
  lock in `S/lifetime.rs` (W3). The recovery marker is not in it (W4). The
  test also fails if a table row no longer exists, so the table cannot go
  stale. It **rejects** any other way of silencing the lints in production
  code: an inner `#![allow(…)]`, an `allow` on a `mod`, `impl` or `use`
  item, `#[expect(…)]`, `#[cfg_attr(…, allow(…))]`, and any `allow` of
  `clippy::all`, `clippy::style` (the group both lints belong to) or
  `warnings`.
- **Negative controls:** a fixture crate,
  `tests/fixtures/ownership-guard-negative`, with one planted
  `Command::new`, one `tokio::fs::write`, one `NamedTempFile::persist`, one
  `UdpSocket::bind` and one `Transcriber::load`, linted with the same
  `CLIPPY_CONF_DIR`, must report all five. Fixture source strings for the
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

- **Every PR** (CI, on the binary from the existing "GPUI release and
  bundle (macOS only)" step, `.github/workflows/ci.yml:56`):
  `nm -u` on `gitterm-gpui` lists its imported symbols. Against a reviewed
  allowlist (`gpui/ownership-guard/imports.txt`), the check fails on any
  import from the watched set: `posix_spawn`, `posix_spawnp`, `fork`,
  `vfork`, `execve`, `execvp`, `FSEventStreamCreate`, `kqueue`, `bind`,
  `listen`, `xpc_connection_create`, `LSOpenCFURLRef`. std's
  `process::Command` imports the spawn family together, so while
  `S/os_activation.rs` exists the allowlist keeps `posix_spawnp` and the
  symbols that come with it, with that reason; G4 cannot tell launchctl from
  another spawn, and G2 and G5 do. It catches a new kind of call (a watcher,
  a listener, an XPC launch) that reaches the binary by any path, including a
  dependency. Slice 0 records today's import set; slice 6 pins the reduced
  one.
- **Bundle** (an extension of `scripts/verify-gpui-bundle.sh`):
  - `nm -a "$APP/Contents/MacOS/gitterm-gpui"` has no `whisper_init`,
    `whisper_full` or `ggml_init` symbols. The bundled agent binary must have
    them, as a sanity check.
  - The GPUI `Info.plist` keeps `NSMicrophoneUsageDescription`.
  - `codesign -d --entitlements -` shows no entitlement beyond today's.
  - No `*.bin` model file in the bundle.
- **Negative controls:** the import check on a fixture binary that calls
  `FSEventStreamCreate`, and the bundle check on the last pre-Stage-9 bundle
  (whisper symbols), must fail.

**G5 · Runtime process audit** (`scripts/audit-client-runtime.sh`).

- **When (decided).** On the gate machine, as a **pre-merge step for every
  PR touching `gpui/`, `crates/gitterm-core/` or `Cargo.lock`**, and for the
  release proof. The coordinator runs it and acts on failures. eslogger needs
  root and Full Disk Access for the terminal, which the owner grants once
  (O9).
- **Setup.** It launches the **shipped** GPUI binary with isolated `HOME`,
  `GITTERM_V6_CONFIG_DIR`, `GITTERM_GPUI_CONFIG_DIR`,
  `GITTERM_V6_AGENT_CONFIG_DIR` and `TMPDIR` under `$D`. The audit, standing
  in for the OS supervisor, starts an isolated agent; GPUI does not. The UI is
  driven with the existing isolated-HOME, AX and CGEvent-by-PID recipe.
- **Processes and files (authoritative).** Run
  `sudo eslogger exec fork create rename unlink close open` filtered to the
  GPUI PID and its descendants. The audit fails on:
  - any `exec` or `fork` whose parent is GPUI, except the fixture
    `launchctl` that `S/os_activation.rs` runs (its path and arguments are
    checked against the three allowed vectors);
  - **any** `create`, `rename`, `unlink` or `close`-with-modification by
    GPUI outside the framework allowlist, wherever it is. The allowlist is
    path prefixes, each with a reason: `~/Library/Caches/com.cree8.gitterm.gpui`,
    `~/Library/WebKit/…`, Saved Application State, and under `$D` exactly
    `gpui.stderr.log` (and its rotation), the Safe Mode marker and the
    single-instance lock. Keychain writes run in `securityd`, not GPUI;
  - any GPUI `open` of a `models/*.bin` file.
- **Launches through LaunchServices or XPC.** `cx.open_url` (a URL or file
  click, Stage 8 E3) asks LaunchServices, and launchd runs the target, so
  its `exec` parent is launchd, not GPUI. An XPC service launch looks the
  same. The audit lists every `exec` whose responsible process is GPUI (the
  ES `responsible_audit_token`; slice 0 confirms eslogger prints it on the
  gate machine) and fails on any that is not the scenario's own click target.
  Where the OS does not report a responsible process, such launches are out
  of the audit's reach; G2 (no direct spawn) and G4 (no
  `xpc_connection_create` or `LSOpenCFURLRef` import beyond the allowlist)
  cover them.
- **Cross-check without root**, in CI on every PR touching `gpui/`,
  `crates/gitterm-core/` or `Cargo.lock`:
  - sample GPUI's descendants every 25 ms (`proc_listchildpids` through a
    small `examples/process_audit.rs`);
  - snapshot and diff the whole isolated `HOME` tree before and after;
  - check listeners every second with
    `lsof -nP -a -p $PID -iTCP -sTCP:LISTEN`, `-iUDP` and `lsof -a -p $PID -U`.

  Any child process, any change outside the allowlist, or any listener fails
  the run.
- **Scenarios**, each with the agent enabled, unavailable, outdated and
  restarted mid-run: startup; open a workspace; new chat; terminal; Find; open
  a file and an artifact; Open in browser; Open in editor; attach an image;
  Preview mode; Safe Mode; Start agent (fake activation); dictation; quit.
  - The dictation scenario on the gate machine plays a `say` phrase through
    the speakers while the AX driver presses the shortcut. It asserts that the
    only `Dictate` stream reaches the loopback endpoint, that a remote
    workspace's fake remote agent receives no `Dictation` call, and that the
    text lands in the composer.
- **Idle phase:** 10 s with zero GPUI file events, zero children and zero
  listeners, and GPUI CPU time within the desktop budget. A 10 s window
  cannot see loops with a longer period: the 15 s loops (B2, B9) and the
  task host's 15 s deadline (B7) would not fire in it. The timer source check
  in G2 covers those loops; the release proof runs the idle phase for 65 s as
  well.
- **Negative control:** the same matrix run against the last v6 release
  bundle must report its known violations, which the script names: it opens
  the model file, starts the Preview agent child, spawns `osascript` for a
  notification, and writes `settings.json` on a theme change. If it reports
  none, the audit is broken.

**Release proof** (master plan, run and recorded in the Stage 9 PR):

1. G1–G4 pass in CI on the merged head for every supported client, including
   Preview and Safe Mode builds, and the 1(b)–8 guards still pass. The
   Stage 2 packaging guard confirms that no Iced entry point (D14) ships.
2. G5 passes for the full scenario matrix, with the 65 s idle phase. Its
   negative control fails as expected. Allowed exceptions are only the
   `CLIENT_OWNED` rows, OS-protected connect credentials, framework caches
   and the iOS OS input path.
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
| 0 | Precondition, measurement and inventory test | Merge `origin/v6`; the precondition checks above; measure the in-process latency and memory baseline (§3, `examples/stt_bench.rs`, development only) and the launchd-started candidate's environment; confirm the TCC silence behaviour (§2.5); pin the `ggml-base.en.bin` digest; record the iOS recognizer configuration; resolve G2's symbol paths; record G4's current import set; check whether `src/main.rs` still compiles (G3); check P11 and W12 reachability. Add `tests/client_ownership_inventory.rs`: it runs the §1.2 scan and compares the sites with `gpui/ownership-guard/inventory.toml` (one row per site, keyed by file, enclosing function and pattern, with its owner) | `client_ownership_inventory_has_an_owner_for_every_site`: fails on a site with no row, on a row with no site, and on a row whose owner is an earlier stage (reported as that stage's gap). Its negative control plants an unlisted `Command::new` in a fixture source string |
| 1 | Core feature split and streaming framing | `gitterm-core`: `stt-capture = [cpal]` (`Recorder`, downmix, incremental resampler, f32 framer, running stats) and `stt-inference = [whisper-rs]` (`Transcriber`, with progress and abort hooks and the explicit thread count). `stt` = both, kept only while Iced compiles. No behaviour change | `chunked_resampler_matches_whole_buffer` (random input at 44.1/48/16 kHz, arbitrary chunk splits, bitwise-equal f32); `running_stats_match_should_transcribe` (the threshold edge cases from `C/dictation.rs:347-358`); `f32_framer_emits_100ms_frames_and_flushes_tail`; `transcriber_sets_v6_thread_count`; `capture_feature_builds_without_whisper` (CI `cargo check -p gitterm-core --no-default-features --features stt-capture`) |
| 2 | Agent `Dictation` service (additive) | Proto, service, status and watch, admission, quotas, the inference thread at `USER_INITIATED`, the one-time transfer and adoption, capability `dictation_v1`. No client uses it yet | `dictation_admits_only_local_owner` (shared bearer on loopback and remote, phone, wrong token); `start_refused_before_accept_when_disabled_missing_incompatible_preparing`; `second_start_gets_already_active` (while receiving and while transcribing); `limits_refuse_oversize_frame_unaligned_bytes_seq_gap_too_long_and_faster_than_realtime`; `stall_fails_capture_after_3s`; `cancel_aborts_inference` (abort-callback count > 0, no `Result`); `dropped_stream_frees_buffer`; transfer: `transfer_refuses_symlink_hardlink_wrong_owner_bad_magic`, `transfer_resumes_after_interrupt`, `receipt_prevents_second_import`, `deleted_agent_model_is_missing_not_reimported`, `placed_model_adopted_once`; `status_start_loads_no_model` (instrumented load count 0 across 10 service starts with a receipt); `audio_never_persisted` (scan the agent root and log for a fixture byte signature after 20 captures); `transcript_text_not_logged`; `rss_returns_after_jobs`; `status_watch_emits_only_on_change`; `transcript_matches_in_process` (the §3 fixtures, byte-identical) |
| 2i | Model install (only if O2 is approved) | `InstallModel` and `CancelInstall`: pinned URL and digest, staging, trial load, resume, progress | `install_refuses_digest_mismatch`; `install_resumes_partial`; `install_cancel_leaves_inactive`; `install_requires_local_owner`. All use a local HTTP fixture with no external network |
| 3 | GPUI cutover | `Engine` becomes capture on its own thread plus a `Dictate` stream to the local agent; the `Connecting` phase (§2.4); the microphone opens after `Accepted`; capture ID binding; the permission states (§2.5); `DictationIndicator` entity; status-driven availability through `WatchStatus`; `stt_enabled` live from `HostSettings`; `[STT]` text moves to the indicator; delete the GPUI model path and `Transcriber` use; GPUI `stt` → `gitterm-core/stt-capture` | The existing `S/dictation.rs` tests, ported to a fake agent (origin kept across a focus switch, closed or replaced pane writes nowhere, capture layers respected, Preview refusal, second toggle during transcription, silent, empty and failed results); new: `unavailable_agent_never_opens_microphone` (engine `start` count 0 for stopped, outdated, missing model, `ACTIVE`); `connecting_phase_toggle_focus_close_and_timeout` (second toggle aborts, focus change keeps the origin, closed origin cancels on `Accepted`, no `Accepted` in 2 s times out; engine `start` count 0 in each); `capture_runs_off_ui_thread` (the fake engine records its thread; start and drop on the same non-UI thread); `denied_microphone_zero_frames_cancel_and_show_reason`; `permission_prompt_zero_prefix_then_speech_transcribes`; `client_stall_cancels_after_2s_of_frames`; `link_loss_stops_capture_discards_and_offers_retry`; `remote_pane_dictates_to_local_loopback` (the fake remote agent gets zero `Dictation` calls; the text reaches the remote composer through the existing path); `late_or_duplicate_result_inserted_once`; `silent_recording_sends_cancel_not_finish`; `auto_stop_at_300s` (simulated clock); `stt_errors_shown_in_indicator`; `pulse_and_progress_render_only_indicator` (render counters); the idle budget assertion from §3 |
| 4a | Recreate directory and resume (W11) | `RecreateDirectory` becomes a flag on the agent's resume request. The agent runs `create_dir_all` on the recorded cwd, as GPUI does today; no new catalog containment (decided) | `recreate_resume_creates_dir_in_agent_only` (GPUI under an isolated `TMPDIR` and `HOME` creates nothing; the fixture agent records the create); `recreate_resume_needs_agent` |
| 4b | Unowned client work (P6, P11, B3) | P6: the agent's PR review action returns the review checkout directory; GPUI no longer calls `gh_identity`. P11: the external-run watch is deleted, or moved to the agent's chat runtime if slice 0 found it reachable. B3: run-tab URL detection runs on the tab's terminal output change and notifies the bottom panel only; the 2 s poll goes | `review_checkout_resolved_by_agent` (GPUI spawns nothing; fixture agent records the request); `gpui_has_no_external_run_watch` (or `codex_exec_runs_observed_by_agent` if moved); `run_tab_url_detected_on_output_without_poll` (no timer; one bottom-panel render per detection, zero `Shell` renders) |
| 5 | Stage 9 floor and core gating | Raise the local client floor through the Stage 4 mechanism. Delete every `STAGE9-FLOOR` item Stage 8 leaves: the Preview compatibility spawn in `S/chat/preview_agent.rs` (P3) and the agent's legacy `ReadFile`/`ListDir` handlers, which the agent now refuses for every caller (only the directory-only picker `ListDir` stays). Move core's spawn, listen, watch and write entry points and the `notify`, `warp` and `axum` dependencies behind `agent-host` (§4, Structure) | `stage9_floor_refuses_older_clients` (a fixture client below the floor gets "Update GitTerm"); `preview_without_preview_agent_v1_shows_update_agent` (no child process; descendant sampling); `legacy_read_shapes_refused_for_every_caller` (with and without `gitterm-stage8: v1`, local owner and shared bearer); `picker_listdir_still_served`; `no_stage9_floor_markers_remain` (counts 0); `core_host_entry_points_need_agent_host` (compile probes: each gated function fails to build in a fixture crate without `agent-host`) |
| 6 | Final guard | G1–G4 in CI, with negative controls; G5 script and its cross-check; the `CLIENT_OWNED` table; the pinned clippy list; the timer allowlist; the inventory test from slice 0 becomes part of the guard | The guard tests themselves; each negative control must fail |
| 7 | Release proof | Run and record §4 "Release proof" 1–6 | (evidence, recorded in the PR) |

Slices 1, 2 and 2i are additive. Slice 3 is the dictation cutover. Slices
4a, 4b and 5 are independent of slice 3 and of each other, and each is a
separate PR; they touch different files and can run in parallel. Slice 6
needs 3, 4a, 4b and 5. Attachments and turn snapshots are Stage 8's (D8, M1),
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
   **Install speech model** if O2 is approved.
4. **`[STT]` errors move from stderr to the indicator.** Start failures,
   model and transcription errors, the terminal write failure and the
   silence notes show in the indicator and its tooltip. The detail stays in
   `gpui.stderr.log`.
5. **A 300 s maximum per recording** (O3). v6 was unbounded, and its memory
   grew with the recording.
6. **Link loss discards the recording.** An interrupted capture or
   transcription shows "retry", and the audio is gone. v6 had no link to lose.
7. **A stalled agent cancels the recording after 2 s.** When 2 s of frames
   cannot be sent, capture stops with "Dictation stalled · retry". v6
   buffered locally and never stalled.
8. **Microphone permission is explained.** While the macOS prompt is up the
   indicator says it is waiting for access; a denied microphone ends with
   "No microphone input" and **Open settings**. v6 printed a stderr note.
9. **Progress while transcribing.** The indicator shows a percentage instead
   of v6's static "…". Cancelling (closing the target pane) stops Whisper
   instead of letting it finish.
10. **The microphone opens after the agent accepts.** This adds at most 20 ms
    (p95 bar) before capture starts. A toggle during that moment cancels
    without opening the microphone.
11. **Pulse redraws.** The recording pulse no longer redraws the whole window.
12. **Recreate directory & resume** is done by the agent, so it needs the
    agent. Which directories it recreates is unchanged.
13. **The Stage 9 floor.** GitTerm builds below the floor are refused by the
    agent ("Update GitTerm"). The legacy `ReadFile` and file-listing shapes
    are refused for every caller, so an older GitTerm on another Mac can no
    longer read this host's files; only the folder picker's directory
    listing stays. A Stage 9 Preview never starts its own agent: an installed
    agent without `PreviewAgent` shows **Update agent**.
14. **URL clicks in the terminal window open through the platform**, not a
    `/usr/bin/open` process (Stage 8 E4). The guard keeps it so.
15. **Notifications no longer spawn `osascript`** (Stage 7 N12, its behaviour
    change 5). The guard keeps it so.
16. **`gpui.stderr.log` stays** as GPUI's one diagnostic file (Stage 8 D9),
    now named in the guard's client-owned table, with the Safe Mode marker
    and the single-instance lock.
17. **Bottom run tabs find their URL without a 2 s poll**, and finding it no
    longer redraws the whole window.

## 7. Decisions

| # | Decision | Recommendation or outcome | Who |
|---|---|---|---|
| O1 | Keep the Whisper model loaded between utterances | **No, load per request** (v6 GPUI parity, and inside the latency bar). Residency would be a cache: about the model's working set held for the life of the agent, plus an invalidation rule tied to the receipt digest. The repo rules need an explicit request and review for that. Revisit only if slice 0 shows the load dominates short utterances | Coordinator |
| O2 | An agent-side **Install speech model** action | **Yes.** It runs only on the owner's click, local owner only, downloads the URL v6 already prints with a pinned digest, and is resumable. Without it, a Mac with no V5 model has no way to get one except placing a file by hand | Owner |
| O3 | Maximum recording length | **300 s** (19.2 MB of f32). Long enough not to cut normal dictation, and it bounds agent memory. v6 had no limit | Owner |
| O4 | `stt_model_path` | **Keep it ignored, as v6 is**, and keep round-tripping it (Stage 4). Honouring it now would change which model loads | Coordinator |
| O5 | Transfer acceptance | **Format check plus trial load. Record the digest; do not require the known one.** A custom Whisper model at the v6 path keeps working. Install alone pins the digest | Coordinator |
| O6 | Preview's agent | *Decided:* follow Stage 8's local-owner `PreviewAgent` stream (D11). Stage 9 deletes the `STAGE9-FLOOR` compatibility spawn and the legacy read handlers (slice 5) | Coordinator, decided |
| O7 | Client runtime files and calls | *Decided:* the Safe Mode marker, the single-instance lock, `gpui.stderr.log` (Stage 8 D9) and `S/os_activation.rs` (launchctl `print`/`bootstrap`/`kickstart`, Stage 8 §3.3) are the `CLIENT_OWNED` table, allowed in G2 and G5. The recovery marker follows Stage 8 W6 (Stage 6) and is not an exception | Coordinator, decided |
| O8 | A time-window STT quota | **None.** Only the host's own owner is admitted, and one capture runs at a time | Coordinator |
| O9 | Run eslogger (root, Full Disk Access) on the gate machine for G5 | **Yes.** It is the only check that catches short-lived spawns and writes made by dependencies. The owner grants Full Disk Access once. CI runs the non-root cross-check | Owner (one-time action) |
| O11 | If the latency bar fails only under launchd | **Measure first; do not pre-empt.** If it fails, the options are a lower Whisper thread count, or `ProcessType` in the plist the installer writes (`Interactive` lifts launchd's limits for the whole agent, so it needs the owner). Slice 0's numbers decide | Coordinator; owner if `ProcessType` |
| C1 | Attachments | *Decided:* Stage 8 D8. The agent's `PrepareImage` keeps `sips`, so output bytes match v6. Former slice 5a and O10 are deleted | Coordinator, decided |
| C2 | Turn snapshots | *Decided:* Stage 8 M1. Former slice 5b's snapshot part is deleted | Coordinator, decided |
| C3 | Recreate directory | *Decided:* keep today's behaviour: any recorded cwd is recreated, and the agent does the create. No new catalog containment | Coordinator, decided |
| C4 | Dictation concurrency | *Decided:* concurrency 1 with `ALREADY_ACTIVE`; no queue, no `BUSY`, no `QUEUED` | Coordinator, decided |
| C5 | Sample format | *Decided:* f32 frames (about 64 kB/s over loopback), so transcripts can match v6 exactly. The former "PCM16 on the wire" behaviour change is deleted | Coordinator, decided |
| C6 | Model trial load | *Decided:* only at transfer, install or adoption; the receipt is trusted afterwards; no load at service start | Coordinator, decided |
| C7 | G5 authority | *Decided:* eslogger on the gate machine as a pre-merge step for PRs touching `gpui/`, `crates/gitterm-core/` or `Cargo.lock`, plus the release proof. The coordinator acts on failures. O9 stays the owner's | Coordinator, decided |
| C8 | Guard structure | *Decided:* core's spawn, listen, watch and write entry points behind `agent-host`; G1 proves the feature absent from the GPUI graph; G4 checks the GPUI binary's imports on every PR against a reviewed allowlist | Coordinator, decided |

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
