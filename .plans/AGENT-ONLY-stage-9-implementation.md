# TRU-150 · Stage 9 implementation: agent speech-to-text and the final client guard

The source of record is "Stage 9 · Agent speech-to-text and final client
guard" in the agent-only master plan (`AGENT-ONLY-master-plan.md`), with its
Principal model, Store handoff, Done checklist §1–5 and Release proof. This plan
also builds on:

- the Stage 4 plan (`AGENT-ONLY-stage-4-implementation.md` at `ff08f78a`),
  which imports `stt_enabled` (keeping field presence) and `stt_model_path`
  into the host settings snapshot and leaves STT consumption to this stage;
- the master plan's Stage 8 section. The Stage 8 plan was not pushed when
  this plan was written. Slice 0 re-checks this plan against it;
- the Stage 5, 6 and 7 plans (branches at `fa653174`, `ea0c76ae`, `7a4009f5`)
  for the rows they own and the guards they add;
- the owner decisions IPHONE-DICTATION (keep Apple's on-phone recognizer as an
  input device), PI-CHATS (the final guard fails on any GPUI provider spawn),
  ICED-RETIRE-SCOPE (the agent keeps its embedded microphone string),
  AGENT-ONLY and AGENT-OWNS-ALL.

This plan does not restate those documents.

**Line references** are pinned to `9a312379`, the Stage 3 branch head. That
head contains 1(b) and 1(d). `S/` is `gpui/crates/shell/src/`, `CH/` is
`gpui/crates/chat/src/`, `C/` is `crates/gitterm-core/src/`, `A/` is
`src/agentd/`. The build lands after Stages 4 and 8.

**Precondition check, slice 0.**

- Merge `origin/v6` into the Stage 9 branch. Never rebase (repo rule).
- Confirm on `v6`:
  - Stage 4: `HostSettings` serves `stt_enabled` and the local-owner path is
    the device-identity listener;
  - Stage 8: OS activation and the service health projection, including
    Preview's own service label;
  - the guards from Stages 1(b), 3, 4, 6, 7 and 8.
- Re-pin every row of §1. If a row this plan assigns to an earlier stage is
  still reachable, report it to the coordinator as that stage's gap. The final
  guard fails on it either way.

## 1. Inventory (done is measured against this list)

### 1.1 Desktop dictation today

| ID | Where | What it does today | Stage 9 destination |
|---|---|---|---|
| D1 | `S/dictation.rs:35-47` (`Engine`, `CoreEngine::start`), `C/dictation.rs:118-189` (`Recorder::start`), `:191-225` (default input with a fallback to the first working device) | CPAL capture on the UI thread's start call. Each callback downmixes into one growing `Arc<Mutex<Vec<f32>>>` at the device rate (about 192 kB/s at 48 kHz) | **Stays in the client.** Keeps device selection and fallback. Frames are streamed to the agent instead of buffered (§2.3) |
| D2 | `C/dictation.rs:35-56` (`downmix_f32`, `downmix_i16`), `:58-79` (`resample`, linear, whole buffer), `:17-33` (`audio_stats`), `:82-86` (`should_transcribe`: 0.25 s minimum, near-silence by RMS and peak), `:90-114` (`recording_diagnostics`) | Framing and the silence filter. Resampling runs inside `Transcriber::transcribe` on the inference thread | **Client.** Downmix is kept. The resampler becomes incremental and runs per chunk, giving output identical to `resample`. PCM16 quantisation is added. Statistics become running sums, so the filter needs no whole buffer |
| D3 | `S/dictation.rs:48-67` (`CoreEngine::stop`): model path `desktop_config_dir()/models/ggml-base.en.bin` (`:58-60`), then `Transcriber::load` and `transcribe` in one background job (`:62-65`) | GPUI loads the 148 MB model **on every utterance** and runs Whisper in-process on the GPUI background executor. `stt_model_path` is ignored | **Agent.** Removed from GPUI |
| D4 | `C/dictation.rs:240-308` (`Transcriber`): `load` (`:245-268`, missing-model text with a `curl` command `:246-254`); `transcribe` (`:270-307`, greedy, `language=en`, `no_speech_thold 0.6`) | Model load and inference | **Agent**, behind the new core feature `stt-inference`. Parameters are unchanged |
| D5 | none | No install. A missing model surfaces only as the stderr `curl` hint (D4). There is no UI | Agent model status (§2.5), with an Install action if decided (§7, O2) |
| D6 | `src/config_import.rs:55` (`("models", Plan::Copy)`) | The V5 first-launch import copied `models/` into the desktop root. That copy is the only model source on an upgraded Mac | One-time verified transfer into the agent root (§2.6). The source stays historical |
| D7 | `C/settings.rs:220,683-686,710-712` (`stt_enabled` defaults to true; `stt_model_path`); `S/lib.rs:887-888` (`Dictation::new(settings.stt_enabled)`, read once at startup) | Enable flag read once. Path never read | Agent reads both from the Stage 4 `HostSettings` snapshot. GPUI follows `stt_enabled` through `HostSettings.Watch` |
| D8 | `S/dictation.rs:70-131` (`Origin`, `Phase`, `toggle`); `:134-152` (`dictation_origin`); `:236-257` (`dictation_target` rejects a closed, switched or replaced pane) | Destination binding by pane and view entity | **Client**, unchanged. A capture ID is added |
| D9 | `S/dictation.rs:193-235` (`finish_dictation`): chat `insert_dictation` (`CH/view.rs:588-596`, `CH/composer.rs:371`) with focus only if still active; terminal raw bytes (`C/dictation.rs:9-11`) unless `pty_blocked` | Insertion | **Client**, unchanged |
| D10 | `S/dictation.rs:173-190` (500 ms pulse calls `cx.notify()` on `Shell`); `:261-283` (indicator); `S/lib.rs:3945` (`mic:` in the workspace bar) | Each pulse re-renders the whole `Shell` view | A separate indicator entity. Pulse and progress notify only that entity (§3) |
| D11 | `S/dictation.rs:153-157` (Preview refuses dictation); `S/lib.rs:5244-5246` (`IcedStt` menu context); `:5428-5430` (`SttToggle`); `S/app_menus.rs:62,232-233,872` | Entry points | Unchanged. Availability also follows agent status (§2.10) |
| D12 | `crates/gitterm-core/Cargo.toml:10,35-36` (`stt = [whisper-rs, cpal]`); `gpui/crates/shell/Cargo.toml:9`; `gpui/Cargo.toml:15`; `Cargo.toml:86-87` (root `default = ["stt"]`) | A single feature links both capture and inference into GPUI and into the root crate (Iced and the agent) | Split into `stt-capture` (cpal) and `stt-inference` (whisper-rs). GPUI gets capture only. The agent gets inference (§5, slice 1) |
| D13 | `Info.plist:5-6`, embedded into both root binaries by `build.rs:19-28`; `scripts/bundle-gpui.sh:56-57`; `scripts/verify-gpui-bundle.sh:33`; `tests/gpui-bundle-scripts.sh:84,224` | Microphone usage strings | GPUI keeps its string because it captures. The agent keeps its embedded string (ICED-RETIRE-SCOPE) but never opens a microphone (guard G3) |
| D14 | `src/main.rs:2039-2043` (Iced model path), `:2061`, `:7558-7562` (Iced keeps a loaded `Transcriber`) | The retired Iced path | Not a shipped client after Stage 2. The guard checks it stays out of packaging (G5) |
| D15 | `crates/gitterm-mobile/src/voice.rs:17-27` (`VoiceInput::Transcript(String)`), `C/chat/voice.rs` | iOS hands-free mode receives **text** from the app's OS recognizer. There is no audio or model in this repo's mobile surface. The phone web UI has no speech code | Unchanged (IPHONE-DICTATION). Audit in G1 and G5 |

### 1.2 Remaining client process, write, listener and background sites

The scan uses the production-only rule from `tests/workspace_catalog_guard.rs`
(it skips `#[cfg(test)]` items, `tests` and `*_tests` files) over
`gpui/crates`. Rows owned by an earlier stage are listed so the final guard
can check them. **Gap** rows have no owner in any stage plan, so Stage 9 owns
them.

| ID | Where | Kind | Owner |
|---|---|---|---|
| R1 | `CH/view/attachments.rs:84-91` (write the sent image to scratch, run `/usr/bin/base64 -D`), `:226-262` (write a TGA scratch file, run `/usr/bin/sips` to re-encode and resize, run `/usr/bin/base64`) | helper processes and temporary files in production | **Gap** → slice 5a |
| R2 | `S/chat/preview_agent.rs:162-170` (`Command::new(agent) serve --preview-claude`, `kill_on_drop`). Stage 6 slice 4 adds another GPUI-started isolated Preview agent | client-spawned agent process | **Gap** against the final guard. Stage 8 gives Preview its own service label, so slice 5e moves the start to OS activation (§7, O6) |
| R3 | `S/agent_lifecycle.rs:148,170,202` (version probe, installer, `launchctl`) | spawn | Stage 8 |
| R4 | `S/task_host_runs.rs:875` (`git`), `S/task_host_launch.rs:2440-2485` (brief docs write), `S/task_host.rs:314-331,2470` | spawn and writes | 1(b) and 5. The Stage 7 guard covers `Command::new("git")` |
| R5 | `S/task_host.rs:787,809,843` (`ListenerBind::LoopbackEphemeral`: MCP backends and the log server) | listeners | Stage 6 (MCP), Stage 8 (log and content server) |
| R6 | `S/view_preferences.rs:25`, `S/lib.rs:2090`, `S/chat/controls.rs:237` (`edit_settings`); `S/live.rs:25-26` (`live-source.json`); `S/work_background.rs:402-404` | writes | Stage 4 (S2–S5, S17, I9, I13, W rows) |
| R7 | `S/pr_live.rs:929-933`, `S/task_host_mirror.rs:994` (`merge_plan::write_atomically`) | writes | Stage 6 (its guard lists `merge_plan::write_plan` and `merge-plans`) |
| R8 | `S/content/actions.rs:121` (temporary HTML) | write | Stage 8 |
| R9 | `S/sessions.rs:3210-3226`: **Recreate directory & resume** runs `create_dir_all` on the recorded cwd | creation by the client | **Gap** → slice 5c |
| R10 | `S/workspace_config.rs:2386-2389,2420-2445`: `save_live_workspace_for` removes a folder created for an unsaved workspace | creation and cleanup | Stage 3 residue. Slice 0 checks reachability; if reachable → slice 5d |
| R11 | `S/chat/background.rs:119-130,200-212`: a periodic turn-snapshot sweep through `chat_shutdown.enqueue_snapshot_maintenance` (`C/turn_snapshots.rs`) | background work and deletes | **Gap** → slice 5b |
| R12 | `S/chat/external.rs:10-45`: a 5 s loop that captures the process tree of a local chat's PID (`runtime.local_pid()`) for codex-exec runs | background process observation | **Gap**. After 1(a) a local chat has no client PID, so the loop is expected to be dead code. Slice 5b deletes it, or moves the observation to the agent if slice 0 finds it reachable |
| R13 | `S/browser.rs:575-590` (1 s managed-browser refresh loop) | background work | Stage 6 (managed browser backends). Verified at slice 0 |
| R14 | `S/notifications.rs`, `S/owner.rs`, `S/remote_catalog.rs:252`, `S/remote_shell.rs`, `S/remote_workspaces.rs`, `S/task_host_mirror.rs` timers | background work | Stage 7 (N, M and G rows and its mirror guard) |
| R15 | `S/lifetime.rs:150-196` (GPUI recovery marker), `S/safe_mode.rs:33-39` (Safe Mode launch marker), the Stage 3 client single-instance lock, `S/chat/lease.rs:18-28` (Preview provider `.writer` lease) | client runtime coordination files | Allowed as client-owned (§7, O7), except the Preview lease, which moves with R2 |
| R16 | `gpui/crates/terminal/src/pty.rs:53-62` (`openpty`, `Command::new`) | spawn | Only under `test-local-pty` (`terminal/src/lib.rs:12-13`). G1 keeps that feature out of the shipped graph |
| R17 | Presentation timers: dictation pulse (D10), attention pulse (Stage 7 N10, kept), `CH/copy.rs` copy feedback, `CH/view.rs` and `CH/view/visual.rs` view animation, `S/task_panel.rs:3213,3269,3364` (UI yields) | presentation | Allowed. G2's allowlist names each one with its reason |

Checked against Done checklist §1–5: every row of §1 (process hosting), §3
(writes), §4 (background) and §5 (creation) maps to an earlier stage or to R1,
R2 and R9–R12 above. The §2 switches are removed by their stages. This stage
adds only the STT row of §1 and the dictation part of "Feature and behavior
settings".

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
| `Status(DictationStatusRequest) → DictationStatus` | `{revision, state, detail, model{file_name, sha256, bytes}, limits{sample_rate=16000, channels=1, encoding=PCM_S16LE, max_frame_bytes, max_duration_ms}, install{received, total}?}`. `state` ∈ `READY`, `DISABLED` (`stt_enabled` false), `MODEL_MISSING`, `MODEL_INCOMPATIBLE`, `PREPARING` (transfer or install in progress), `BUSY` (queue full) |
| `WatchStatus(DictationStatusRequest) → stream DictationStatus` | A snapshot, then one event per state, model or limit change. `install` progress is coalesced to 1 % steps |
| `Dictate(stream DictationClient) → stream DictationServer` | Client messages: `Start{capture_id, encoding, sample_rate, channels, language}`, `Audio{seq, data}`, `Finish{samples}`, `Cancel{}`. Server messages: `Accepted{capture_id, limits}`, `Progress{phase: RECEIVING / QUEUED / TRANSCRIBING, received_ms, queue_position, percent}`, `Result{capture_id, text}`, `Failed{code, message}` |
| `InstallModel{request_id}` → receipt; `CancelInstall` | Only if the owner approves O2. Local owner only |

Rules:

- The first client message must be `Start`, within 2 s, or the stream ends
  with `InvalidArgument`. `Accepted` is sent only if the state is `READY` and
  the quotas in §2.7 admit the capture. Otherwise the reply is
  `Failed{DISABLED / MODEL_MISSING / MODEL_INCOMPATIBLE / BUSY / ALREADY_ACTIVE}`
  and the stream closes. **The client opens the microphone only after
  `Accepted`**, so an unavailable, denied or incompatible agent never starts a
  capture.
- `capture_id` is a client UUID. A second `Start` with an active ID is
  refused. Results are not durable. A capture whose stream is gone has its
  buffer and result dropped. Nothing is retried, because audio is not kept
  anywhere for a retry.
- `seq` must increase by exactly 1. `data` must have an even length no larger
  than `max_frame_bytes`. A violation fails the capture with
  `INVALID_AUDIO`.

### 2.3 Audio framing and limits

- **Client framing.** The client downmixes (D2), resamples incrementally to
  16 kHz, quantises to PCM16 little-endian and sends a frame every 100 ms
  (1,600 samples, 3,200 bytes). The cpal callback only pushes into a bounded
  channel of 20 frames (2 s). A sender task on the GPUI background executor
  writes frames to the stream. If the channel is full, the agent or link has
  stalled: capture stops, the client sends `Cancel` and the indicator shows
  "Dictation stalled · retry".
- **Wire format.** Mono, 16 kHz, PCM16, 32 kB per captured second, as the
  master plan states. `max_frame_bytes` = 16 KiB (0.5 s).
- **Duration.** `max_duration_ms` = 300,000 (9.6 MB of PCM16; O3). The client
  stops capture at the limit and sends `Finish`. The agent refuses bytes past
  the limit with `TOO_LONG`. v6 has no limit (§6).
- **Silence filter.** At stop the client applies `should_transcribe` to its
  running statistics, with the exact v6 thresholds (`C/dictation.rs:13-15`).
  A recording that fails the filter sends `Cancel`, not `Finish`, so the agent
  never runs inference on it. `recording_diagnostics` keeps its text.
- **Transient audio.** The agent holds frames in one `Vec<i16>` per capture,
  in memory. Audio is never written to disk, logs, transcripts, receipts or
  retry payloads. Agent logs record `capture_id`, duration, byte count, phase
  timings and outcome only, never audio bytes and never the transcript text.

### 2.4 Progress and cancel

- `Progress{RECEIVING}` is sent at most once per second during capture (used
  for the client's stall check). `QUEUED{position}` is sent on each change.
  `TRANSCRIBING{percent}` comes from whisper-rs 0.15.1
  `FullParams::set_progress_callback_safe` (present in the locked crate,
  `whisper_params.rs:571`), sent in 10 % steps only.
- **Cancel.** A client `Cancel`, a dropped stream or a closed destination
  (the client sends `Cancel` when `dictation_target` fails) has three cases:
  - **receiving:** the buffer is freed;
  - **queued:** the job is removed;
  - **transcribing:** an abort flag is set and checked by
    `set_abort_callback_safe` (`whisper_params.rs:617`), so Whisper stops
    within one decoder step and the result is discarded.

  The test counts abort-callback hits.
- **Stalls.** During `RECEIVING`, no `Audio` for 3 s fails the capture with
  `STALLED`. After `Finish`, the client waits for `Result` for up to the
  measured inference p99 at that length plus 10 s (slice 0 fixes the
  constants), then cancels with "Dictation timed out · retry".
- **Binding.** `Result` carries `capture_id`. The client inserts only if the
  phase is still `Transcribing` with that ID and `dictation_target` still
  matches (D8). A duplicate or late result is dropped. Insertion keeps v6
  semantics (D9). Submission still needs its own action.

### 2.5 Model status

The agent computes status off the async runtime at service start, and again on
a settings change, a transfer, an install, or a load failure:

- `DISABLED` if `stt_enabled` is false.
- `MODEL_MISSING` if `<agent root>/models/ggml-base.en.bin` is absent and no
  transfer source exists. `detail` names the agent-root path. If O2 is
  approved, the client offers **Install speech model**.
- `MODEL_INCOMPATIBLE` if the file fails the format check or a trial load.
  `detail` gives the reason, such as a bad magic number, unexpected
  hyper-parameters or a whisper load error.
- A per-request load failure moves the status to `MODEL_INCOMPATIBLE` and
  fails that capture with the same code.

The client shows these states in the existing mic indicator and its tooltip.
They are not stderr lines (§6).

### 2.6 One-time model transfer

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
   the receipt `{source, source_size, source_mtime, sha256, format, agent_version, at}`.
   An interruption leaves the destination inactive, and the next start
   resumes from the same staging name.
6. **Afterwards.** The source is never read again, including when the agent
   copy is later deleted. That case is `MODEL_MISSING`. Re-acquiring a model
   uses Install (O2) or a file the owner places at the agent path. It is never
   a second import.

**Model install (owner decision O2).** If approved, `InstallModel` downloads
the pinned upstream URL, the same one v6's error text prints
(`C/dictation.rs:252`), into the staging name. It checks the pinned digest and
the format, then activates as above. It is resumable, cancellable and local
owner only. It runs only when the owner clicks, never automatically.

### 2.7 Quotas

| Bound | Value | On violation |
|---|---|---|
| Principal | local owner on loopback only | `PermissionDenied` |
| Active captures per connection | 1 | `ALREADY_ACTIVE`, before the microphone opens |
| Inference concurrency per host | 1, on one dedicated blocking thread, never the tonic runtime | Later captures queue |
| Finished captures waiting per host | 2 | `BUSY` at `Start`, before the microphone opens |
| Capture duration and bytes | 300 s, 9,600,000 bytes | `TOO_LONG` |
| Frame size | 16 KiB, even length | `INVALID_AUDIO` |
| Rate | `received_ms ≤ elapsed_since_Accepted + 2,000 ms` | `INVALID_AUDIO`. This stops a client pushing faster than real time |
| Start and stall | `Start` within 2 s; no 3 s gap while receiving | `InvalidArgument`, `STALLED` |

There is no time-window quota, because the only admitted principal is the
host's own owner (O8).

### 2.8 What stays in the client

The client keeps microphone permission (its bundle string, D13), device
selection and capture (D1), framing and the silence filter (D2, §2.3),
destination binding (D8), insertion (D9), the indicator, and the `SttToggle`
shortcut and menu (D10, D11). It holds no model, path or inference code, and no
audio after a frame is sent.

### 2.9 iOS (IPHONE-DICTATION, decided)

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

### 2.10 Agent-down and link behaviour

- If the status is not `READY`, or the link is down, unauthenticated or
  outdated, `SttToggle` opens no capture. The indicator shows the reason, for
  example "Agent stopped · Start", "Update agent", "Speech model missing" or
  "Dictation off", and offers the Stage 8 repair action where one exists.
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
| Idle, dictation enabled | No STT timers or waits. One `WatchStatus` stream per installation, silent until a state change | 0 renders |
| Captured audio | Per cpal callback: downmix, resample, quantise and one bounded channel push, O(samples). Per 100 ms: one 3.2 kB gRPC message over loopback. Agent: one `Vec` append | 0 renders per frame |
| Recording indicator | 500 ms pulse | Only the indicator entity (today the whole `Shell`, D10). No pane renders |
| Transcription | Agent: one job on the inference thread. Client: at most 10 progress events | Only the indicator entity, at most 10 renders |
| Result | One insertion into the originating composer or PTY | That pane only |
| Status change | One event | Only the indicator, and the menu context on its next build |

**Latency bar, measured on the gate machine in slice 0.** Fixtures are
generated at test time with macOS `say` into 16 kHz PCM16 at 3, 10, 30, 60 and
300 s, with known text. No audio is committed, because the repository is
public.

- **Baseline:** today's in-process path. That is `Transcriber::load` plus
  `transcribe` on the f32 samples, which is what GPUI runs (D3), timed from
  stop to text.
- **Candidate:** the agent path, timed from `Finish` sent to `Result`
  received, over the real loopback listener. 10 runs at each length.
- **Bar at each length:**
  - agent p50 ≤ baseline p50 + 100 ms, and agent p95 ≤ baseline p95 + 250 ms;
  - `Start` → `Accepted` ≤ 20 ms p95, because the microphone opens after it
    and a slow `Accepted` would clip the first word;
  - transcripts identical to the in-process path fed the same PCM16-quantised
    samples;
  - the word difference between f32 and PCM16 input is recorded (§6).
- The model is loaded per request, as in v6 GPUI, so load time appears in both
  arms. Keeping the model resident would be a cache, so it is a separate
  decision (O1), not part of the bar.
- The gate machine's model identifier and the numbers go into the slice 2 and
  slice 4 PRs.

**Memory.**

- **Client:** at most 2 s of frames queued (64 kB), plus cpal's own buffer.
  The v6 whole-recording f32 buffer goes: 57.6 MB at 300 s and 48 kHz today
  becomes about 0 MB. The silence statistics are three running numbers.
- **Agent:** per capture, at most 9.6 MB PCM16, plus 19.2 MB of f32 during its
  inference. The host peak is one inference (model plus Whisper state; slice 0
  measures peak RSS) plus two queued buffers (19.2 MB).
- After each job, agent RSS returns to within 20 MB of its pre-job value. A
  test asserts this over 20 consecutive 30 s jobs.

**Budgets.** Run the unchanged
`idle_redraw_tests::big_workspace_attention_pulse_budget` after slices 4 and 6.
Add a Stage 9 assertion to the same fixture: with dictation enabled and the
status stream connected, there are zero STT renders, zero frames and zero
status events in the ten idle seconds. A recording fixture asserts that
`Shell` renders do not increase from the pulse: 20 indicator renders in 10 s,
no pane renders.

## 4. The final client guard

These checks run in CI unless marked gate machine. Each has a negative control
that proves it detects a violation.

**G1 · Dependency graph** (`scripts/check-client-ownership.sh`, a CI step on
macOS):

- `scripts/cargo.sh tree --manifest-path gpui/Cargo.toml --workspace --features stt -e normal,build -i whisper-rs`
  prints nothing. The same check runs for `whisper-rs-sys`.
- `-e features -i gitterm-core` on the normal graph shows none of
  `agent-host`, `claude-native-host`, `acp-host`, `legacy-iced-host` or
  `stt-inference`. The GPUI dev-dependencies enable some of them for tests,
  and `-e normal` excludes those.
- `-e features -i gitterm-terminal` shows no `test-local-pty` (R16).
- `cargo tree -p gitterm-mobile -e normal -i cpal` and `-i whisper-rs` print
  nothing.
- **Negative control:** the same script run on a fixture manifest with
  `gitterm-core/stt-inference` enabled must fail.

**G2 · Disallowed calls in shipped GPUI code.** This check is aware of cfg and
resolves paths. Put `gpui/ownership-guard/clippy.toml` outside the default
lookup, so normal `--all-targets` Clippy and tests are unaffected. CI runs:

```
CLIPPY_CONF_DIR=gpui/ownership-guard scripts/cargo.sh clippy --manifest-path gpui/Cargo.toml \
  --workspace --locked --features stt -- -D clippy::disallowed_methods -D clippy::disallowed_types
```

That command covers lib and bin targets only, which is the shipped code.

- **`disallowed-methods`** (slice 0 resolves each path against the merged
  code):
  - processes: `std::process::Command::new`, `tokio::process::Command::new`;
  - providers (PI-CHATS): the provider and launch entry points in
    `gitterm_core::harness::local_launch`, `gitterm_core::harness::claude`,
    `gitterm_core::codex_runner`, `gitterm_core::codex_exec`, and the Pi
    launch entry point;
  - files: `std::fs::write`, `std::fs::File::create`,
    `std::fs::OpenOptions::{write, append, create, create_new}`,
    `std::fs::{create_dir, create_dir_all, rename, copy, remove_file, remove_dir, remove_dir_all}`,
    `gitterm_core::atomic_file::write_atomically`,
    `gitterm_core::merge_plan::write_atomically`;
  - listeners: `std::net::TcpListener::bind`, `tokio::net::TcpListener::bind`,
    `std::os::unix::net::UnixListener::bind`,
    `gitterm_core::log_server::start_server_on`;
  - STT: `gitterm_core::dictation::Transcriber::load`,
    `gitterm_core::dictation::transcribe`;
  - every writer, launcher and timer symbol already listed by the 1(b), 3, 4,
    6, 7 and 8 guards, so one list covers them all.
- **`disallowed-types`:** `whisper_rs::WhisperContext`,
  `std::process::Command`, `tokio::process::Command`, `std::net::TcpListener`.
- **Timers.** A source check in the `workspace_catalog_guard.rs` style allows
  `.timer(`, `tokio::time::{sleep, interval}` and `std::thread::spawn` in
  `gpui/crates` production code only at the R17 sites, each with a reason.
- **Exceptions.** An allowed site carries
  `#[allow(clippy::disallowed_methods, reason = "client-owned: …")]`.
  `tests/client_ownership_guard.rs` lists every such attribute and fails on
  any that is not in its reviewed `CLIENT_OWNED` table (file, symbol, reason).
  The initial table holds only the R15 client runtime markers (O7). The test
  also fails if a table row no longer exists, so the table cannot go stale.
- **Negative control:** a fixture crate,
  `tests/fixtures/ownership-guard-negative`, with one planted
  `Command::new`, one `fs::write` and one `Transcriber::load`, linted with the
  same `CLIPPY_CONF_DIR`, must report all three.

**G3 · Source literals and agent capture.**

- No `gitterm_core::dictation::Transcriber`, `"models"` or `ggml-` model
  names in `gpui/crates` or `crates/gitterm-mobile`
  production code.
- No `cpal` or `Recorder` in `src/agentd` or `src/bin/gitterm-agent`. The
  agent never opens a microphone, even though it keeps its embedded string
  (ICED-RETIRE-SCOPE).
- This extends the union of the earlier stages' file-name guards.
- **Negative control:** fixture strings in the guard's own unit test, as in
  `historical_guard_checks_production_after_inline_test_items`.

**G4 · Shipped bundle** (an extension of `scripts/verify-gpui-bundle.sh`):

- `nm -a "$APP/Contents/MacOS/gitterm-gpui"` has no `whisper_init`,
  `whisper_full` or `ggml_init` symbols. The bundled agent binary must have
  them, as a sanity check.
- The GPUI `Info.plist` keeps `NSMicrophoneUsageDescription`.
- `codesign -d --entitlements -` shows no entitlement beyond today's.
- No `*.bin` model file in the bundle.
- **Negative control:** the script run on the last pre-Stage-9 bundle must
  fail on the whisper symbols.

**G5 · Runtime process audit** (`scripts/audit-client-runtime.sh`, run on the
gate machine for the release proof and nightly). It launches the **shipped**
GPUI binary with isolated `HOME`, `GITTERM_V6_CONFIG_DIR`,
`GITTERM_GPUI_CONFIG_DIR`, `GITTERM_V6_AGENT_CONFIG_DIR` and `TMPDIR` under
`$D`. The audit, standing in for the OS supervisor, starts an isolated agent;
GPUI does not. The UI is driven with the existing isolated-HOME, AX and
CGEvent-by-PID recipe.

- **Processes and files (authoritative).** Run
  `sudo eslogger exec fork create rename unlink close open` filtered to the
  GPUI PID and its descendants. The audit fails on:
  - any `exec` or `fork` whose parent is GPUI;
  - any `create`, `rename`, `unlink` or `close` with modification by GPUI
    under `$D`, a repository or checkout, `~/.config` or `$TMPDIR`;
  - any GPUI `open` of a `models/*.bin` file.

  Framework-owned writes (`~/Library/Caches/com.cree8.gitterm.gpui`,
  `~/Library/WebKit/…`, Saved Application State) are allowed by path prefix,
  each with a reason. Keychain writes run in `securityd`, not GPUI. eslogger
  needs root and Full Disk Access for the terminal, which the owner grants
  once on the gate machine (O9).
- **Cross-check without root**, for CI on every PR touching `gpui/`:
  - sample GPUI's descendants every 25 ms (`proc_listchildpids` through a
    small `examples/process_audit.rs`);
  - snapshot and diff the `$D` tree before and after;
  - check listeners every second with
    `lsof -nP -a -p $PID -iTCP -sTCP:LISTEN` and `lsof -a -p $PID -U`.

  Any child process, any `$D` change outside the allowed framework paths, or
  any listener fails the run.
- **Scenarios**, each with the agent enabled, unavailable, outdated and
  restarted mid-run: startup; open a workspace; new chat; terminal; Find; open
  a file and an artifact; export through the save dialog; Preview mode; Safe
  Mode; dictation; quit.
  - The dictation scenario on the gate machine plays a `say` phrase through
    the speakers while the AX driver presses the shortcut. It asserts that the
    only `Dictate` stream reaches the loopback endpoint, that a remote
    workspace's fake remote agent receives no `Dictation` call, and that the
    text lands in the composer.
- **Idle phase:** 10 s with zero GPUI file events, zero children and zero
  listeners, and GPUI CPU time within the desktop budget.
- **Negative control:** the same matrix run against the last v6 release
  bundle must report its known violations, which the script names: it opens
  the model file, starts the Preview agent child, and writes `settings.json`
  on a theme change. If it reports none, the audit is broken.

**Release proof** (master plan, run and recorded in the Stage 9 PR):

1. G1–G4 pass in CI on the merged head for every supported client, including
   Preview and Safe Mode builds, and the 1(b)–8 guards still pass. The
   Stage 2 packaging guard confirms that no Iced entry point (D14) ships.
2. G5 passes for the full scenario matrix. Its negative control fails as
   expected. Allowed exceptions are only OS-protected connect credentials,
   framework caches, the R15 client markers and the iOS OS input path.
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
   (§2.9) and the mobile crate graph.
6. Record the actual repository (`cargo fmt -- --check`, both Clippy runs,
   `cargo test` with and without `excalidraw`, the GPUI workspace Clippy and
   tests) and GPUI and mobile verification results before declaring the
   migration complete.

## 5. Slices, in order

Each slice is one PR that is correct on its own. Every listed test fails if
its slice is reverted.

| # | Slice | Contents | Tests that fail on revert |
|---|---|---|---|
| 0 | Precondition and measurement | Merge `origin/v6`; confirm Stages 4 and 8; re-pin §1; measure the in-process latency and memory baseline (§3, `examples/stt_bench.rs`, development only); pin the `ggml-base.en.bin` digest; record the iOS recognizer configuration; resolve G2's symbol paths | none (a measurement PR, with numbers in its description) |
| 1 | Core feature split and streaming framing | `gitterm-core`: `stt-capture = [cpal]` (`Recorder`, downmix, incremental resampler, PCM16 framer, running stats) and `stt-inference = [whisper-rs]` (`Transcriber`, with progress and abort hooks). `stt` = both, kept for the still-compiled Iced binary. No behaviour change | `chunked_resampler_matches_whole_buffer` (random input at 44.1/48/16 kHz, arbitrary chunk splits, bitwise-equal f32); `running_stats_match_should_transcribe` (the threshold edge cases from `C/dictation.rs:347-358`); `pcm16_framer_emits_100ms_frames_and_flushes_tail`; `capture_feature_builds_without_whisper` (CI `cargo check -p gitterm-core --no-default-features --features stt-capture`) |
| 2 | Agent `Dictation` service (additive) | Proto, service, status and watch, admission, quotas, the inference thread, the one-time transfer, capability `dictation_v1`. No client uses it yet | `dictation_admits_only_local_owner` (shared bearer on loopback and remote, phone, wrong token); `start_refused_before_accept_when_disabled_missing_incompatible_busy`; `limits_refuse_oversize_frame_odd_bytes_seq_gap_too_long_and_faster_than_realtime`; `stall_fails_capture_after_3s`; `cancel_aborts_inference` (abort-callback count > 0, no `Result`); `dropped_stream_frees_buffer_and_queue_slot`; `queue_of_two_then_busy`; transfer: `transfer_refuses_symlink_hardlink_wrong_owner_bad_magic`, `transfer_resumes_after_interrupt`, `receipt_prevents_second_import`, `deleted_agent_model_is_missing_not_reimported`; `audio_never_persisted` (scan the agent root and log for a fixture byte signature after 20 captures); `transcript_text_not_logged`; `rss_returns_after_jobs`; `status_watch_emits_only_on_change` |
| 3 | Model install (only if O2 is approved) | `InstallModel` and `CancelInstall`: pinned URL and digest, staging, resume, progress | `install_refuses_digest_mismatch`; `install_resumes_partial`; `install_cancel_leaves_inactive`; `install_requires_local_owner`. All use a local HTTP fixture with no external network |
| 4 | GPUI cutover | `Engine` becomes capture plus a `Dictate` stream to the local agent; the microphone opens after `Accepted`; capture ID binding; `DictationIndicator` entity; status-driven availability through `WatchStatus`; `stt_enabled` live from `HostSettings`; delete the GPUI model path and `Transcriber` use; GPUI `stt` → `gitterm-core/stt-capture` | The existing `S/dictation.rs` tests, ported to a fake agent (origin kept across a focus switch, closed or replaced pane writes nowhere, capture layers respected, Preview refusal, second toggle during transcription, silent, empty and failed results); new: `unavailable_agent_never_opens_microphone` (engine `start` count 0 for stopped, outdated, missing model, busy); `link_loss_stops_capture_discards_and_offers_retry`; `remote_pane_dictates_to_local_loopback` (the fake remote agent gets zero `Dictation` calls; the text reaches the remote composer through the existing path); `late_or_duplicate_result_inserted_once`; `silent_recording_sends_cancel_not_finish`; `auto_stop_at_300s` (simulated clock); `pulse_and_progress_render_only_indicator` (render counters); the idle budget assertion from §3 |
| 5a | Attachments in-process (R1) | Re-encode decoded pixels with the `image` crate (PNG only for a PNG source with transparency, else JPEG quality 85; longest side ≤ 1568; the same rules as `CH/view/attachments.rs:204-248`) and encode with the `base64` crate. Both are already in the GPUI lockfile through the shell crate (`base64 0.22`, `image 0.25`). No scratch files | `attachment_prepare_spawns_no_process_and_writes_no_file` (counts in an isolated `TMPDIR`); a parity test on the rules (transparent PNG stays PNG, opaque PNG and other formats become JPEG, resize boundary at 1568); the existing attachment tests |
| 5b | Turn snapshots and external-run watch (R11, R12) | The agent runs turn-snapshot maintenance on its own schedule (with clients closed); GPUI's sweep loop is deleted. The external-run watch is deleted if slice 0 confirms it is dead after 1(a), otherwise moved to the agent's chat runtime | `gpui_runs_no_snapshot_sweep` (G2 timer allowlist); `agent_sweeps_snapshots_headless`; `codex_exec_runs_observed_by_agent` (only if moved) |
| 5c | Recreate directory and resume (R9) | `RecreateDirectory` becomes a flag on the agent's resume request. The agent validates the path against catalog containment (Principal model) before creating it | `recreate_resume_creates_dir_in_agent_only`; `recreate_refuses_path_outside_catalog` |
| 5d | Unsaved workspace folder (R10) | Only if slice 0 finds it reachable: the agent creates and cleans up the folder inside `CreateWorkspace` | `create_workspace_folder_cleanup_is_agent_side` |
| 5e | Preview agent through OS activation (R2, O6) | Only if Stage 8 did not already do it: Preview's agent runs under its Stage 8 Preview service label and root. GPUI requests OS activation and connects as local owner. The `Command::new` supervisor and the provider lease file go | `preview_starts_no_child_process` (descendant sampling); `preview_agent_uses_preview_root_and_label`; Stage 6's `preview_runs_isolated_agent` still passes |
| 6 | Final guard | G1–G4 in CI, with negative controls; G5 script and its cross-check in CI; the `CLIENT_OWNED` table; `core` keeps `stt` only while `src/main.rs` compiles | The guard tests themselves; each negative control must fail |
| 7 | Release proof | Run and record §4 "Release proof" 1–6 | (evidence, recorded in the PR) |

Slices 1–3 are additive. Slice 4 is the cutover. Slices 5a–5e are independent
of each other and of slice 4, and each is a separate PR. Slice 6 needs 4 and
5a–5e. Slices 5a–5e touch different files, so they can run in parallel.

## 6. Behaviour changes versus v6

1. **Dictation needs the local agent.** If the agent is stopped, outdated,
   unauthenticated or busy, the shortcut shows the reason and a repair action
   instead of recording. In v6 dictation worked with no agent.
2. **The model lives in the agent root.** It is copied once from
   `~/.config/gitterm-v6/models`. The 148 MB desktop copy stays as a
   historical file, so disk use doubles until the owner deletes the old copy.
3. **Model problems are visible.** v6 printed a `curl` command to stderr only.
   Missing or incompatible models now show in the mic indicator, with
   **Install speech model** if O2 is approved.
4. **A 300 s maximum per recording** (O3). v6 was unbounded, and its memory
   grew with the recording.
5. **Link loss discards the recording.** An interrupted capture or
   transcription shows "retry", and the audio is gone. v6 had no link to lose.
6. **PCM16 on the wire.** Whisper receives 16-bit samples instead of v6's f32.
   Transcripts can differ in rare cases. Slice 0 records the measured word
   difference on the fixtures.
7. **Progress while transcribing.** The indicator shows a percentage instead
   of v6's static "…". Cancelling (closing the target pane) stops Whisper
   instead of letting it finish.
8. **The microphone opens after the agent accepts.** This adds at most 20 ms
   (p95 bar) before capture starts.
9. **Pulse redraws.** The recording pulse no longer redraws the whole window.
10. **Image attachments.** They are encoded in-process. The JPEG bytes differ
    from `sips` output; the format choice, quality 85 and the 1568 px limit
    are kept.
11. **Turn snapshots are maintained by the agent**, also with no client open.
12. **Recreate directory & resume** is done by the agent, so it needs the
    agent, and it refuses paths outside the catalog.
13. **Preview mode's agent is started by the OS** under its own label (if O6
    and Stage 8 did not already change this).

## 7. Decisions

| # | Decision | Recommendation | Who |
|---|---|---|---|
| O1 | Keep the Whisper model loaded between utterances | **No, load per request** (v6 GPUI parity, and inside the latency bar). Residency would be a cache: about the model's working set held for the life of the agent, plus an invalidation rule tied to the receipt digest. The repo rules need an explicit request and review for that. Revisit only if slice 0 shows the load dominates short utterances | Coordinator |
| O2 | An agent-side **Install speech model** action | **Yes.** It runs only on the owner's click, local owner only, downloads the URL v6 already prints with a pinned digest, and is resumable. Without it, a Mac with no V5 model has no way to get one except placing a file by hand | Owner |
| O3 | Maximum recording length | **300 s** (9.6 MB). Long enough not to cut normal dictation, and it bounds agent memory. v6 had no limit | Owner |
| O4 | `stt_model_path` | **Keep it ignored, as v6 is**, and keep round-tripping it (Stage 4). Honouring it now would change which model loads | Coordinator |
| O5 | Transfer acceptance | **Format check plus trial load. Record the digest; do not require the known one.** A custom Whisper model at the v6 path keeps working. Install alone pins the digest | Coordinator |
| O6 | Preview's agent | **OS-activated under the Stage 8 Preview service label.** GPUI spawns nothing. If Stage 8 already ships this, slice 5e is empty | Coordinator |
| O7 | Client runtime markers (Safe Mode launch marker, GPUI recovery marker, client single-instance lock) | **Allowed as client-owned runtime coordination**, listed in `CLIENT_OWNED`. They are not application state. Moving them to the agent would make Safe Mode depend on the agent, which defeats their purpose | Coordinator |
| O8 | A time-window STT quota | **None.** Only the host's own owner is admitted, and the concurrency and queue bounds already cap the load | Coordinator |
| O9 | Run eslogger (root, Full Disk Access) on the gate machine for G5 | **Yes.** It is the only check that catches short-lived spawns and writes made by dependencies. The owner grants Full Disk Access once. CI runs the non-root cross-check | Owner (one-time action) |
| O10 | Image attachment encoding (R1) | **In the client, in-process.** Encoding is input preparation, like audio framing. It needs no helper process or temporary file, and sending raw images to the agent would add a round-trip for no ownership gain | Coordinator |

Skipped as out of scope:

- streaming phone audio (IPHONE-DICTATION chose the OS recognizer);
- languages other than English and models other than `base.en` (v6 has
  neither);
- partial or live transcripts while speaking;
- keeping the model resident (O1);
- removing the agent's embedded microphone string (ICED-RETIRE-SCOPE keeps
  it).
