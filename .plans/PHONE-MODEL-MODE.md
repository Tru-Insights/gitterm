# TRU-150 — Claude defaults and iPhone pickers

New phone chats inherit the agent host's desktop model, effort and permission mode. iPhone offers Model and Mode in New Chat and beneath the reply box, with Effort where Claude exposes it. ACP and Codex belong to a later stage.

**owner decision PHONE-DEFAULTS-HOST, assumed host**. Defaults come from the Mac running the agent. Keep source selection in one daemon settings loader so a different owner decision changes only that loader.

## Contract

Phone protocol 1 stays in use. On authenticated `GET /api/chats`, a new client offers `chat_start_v1` and `chat_settings_v1` in the comma-separated `X-GitTerm-Phone-Capabilities` header. The daemon returns their supported intersection in `capabilities` and the client echoes negotiated capabilities in the socket hello. The start capability covers launch options and start. The settings capability covers live options, changes and settings state. They describe implementation support. Per-device and per-workspace eligibility comes from the agent.

| Surface | Proposed additions |
| --- | --- |
| Pairing | One Boolean `chat_start_grant` on the existing pairing RPC and stored device record. Only the host's local owner can issue it. Existing and imported pairings default to false. Carry it from the pending code to redemption and require re-pairing to change it. |
| Launch options | `GET /api/workspaces/{workspace_id}/chat-options` returns `defaults`, `models`, `efforts`, `modes` and `can_start`. Choices use opaque IDs and labels, with eligibility and refusal reasons. Effort choices are model-specific. |
| Start | One route, `POST /api/workspaces/{workspace_id}/chats`. Body has a required UUID `session_uid` and optional `model`, `effort`, `permission_mode`. Response returns `chat_id`, `session_uid` and the original resolved `settings`. Open the chat through the existing attachment flow. The later phone listener start/continue stage reuses this route, grant and identity. A continue targets the existing session through the shared attach/restore path. |
| Live settings | Extend the action dispatcher with `POST /api/chats/{chat_id}/change_setting` carrying a UUID `request_id`, `field` (`model`, `effort`, `permission_mode`) and `value` (choice ID). Return `request_id` and `status` (`applied`, `refused` or `uncertain`), with a reason for refusal or uncertainty. Opted-in sockets get `settings` in `opened` and sequenced settings updates. Each snapshot carries `model`, `effort`, `permission_mode` and eligible choices. |

On a fresh start, omitted, null or blank fields inherit independently. Explicit model `default` and effort `auto` request Claude's own selection for that field. Explicit mode `default` requests Claude's `default` permission mode. Snapshots distinguish the resolved launch configuration from values Claude has confirmed. GPUI's in-process phone host and older daemons advertise neither phone capability. Legacy requests receive the existing response and socket shapes, including any newly started Claude chat that fits the existing row and stream schema. A new client on an old host keeps its existing chat flow.

## 1. Share Claude launch resolution

Add one pure core resolver alongside [`new_claude_chat_config`](../crates/gitterm-core/src/chats.rs#L404):

```rust
fn resolve_claude_launch(
    defaults: &ChatDefaults,
    overrides: &ClaudeLaunchOverrides,
) -> ClaudeLaunchSettings
```

The override fields are optional model and mode IDs and an optional effort choice (`Auto` or an explicit ID). The result has optional Claude model and effort arguments and a concrete mode. Reuse `ChatDefaults::new_chat_selection` for configured versus remembered model/effort, and take mode from `DEFAULT_CLAUDE_PERMISSION_MODE` (`default`) in that resolver. An explicit provider-default model or effort omits the corresponding CLI flag. Reuse core's pre-start picker options and live Claude options to validate IDs and combinations. Surface field errors for rejected choices. [`settings.rs:428`](../crates/gitterm-core/src/settings.rs#L428), [`chats.rs:399`](../crates/gitterm-core/src/chats.rs#L399), [`pickers.rs:83`](../crates/gitterm-core/src/chat/transcript_model/pickers.rs#L83), [`claude.rs:276`](../crates/gitterm-core/src/harness/claude.rs#L276)

Have both GPUI seed paths and `new_claude_chat_config` call the resolver. Preserve the desktop snapshot queue behind earlier remembered choices. Advertise `claude_launch_defaults_v1` in the gRPC handshake. GPUI can then preview host settings through the read-only `ClaudeLaunchDefaults` RPC, which returns `settings`, and send a `launch_overrides` object in existing fresh-start JSON with the three optional fields from the phone contract. Both fresh gRPC branches decode this object before validating resolved settings. An empty object requests inheritance and an absent object selects legacy decoding. Use the daemon workspace config root and read-only desktop settings decoder for options and admitted fresh starts, even with the listener off. Preserve the missing/refused settings fallback and log refused reads without writing back. Resumes and active attaches keep their recorded settings. Phone choices are per chat and never enter desktop remember-last. [`controls.rs:12`](../gpui/crates/shell/src/chat/controls.rs#L12), [`controls.rs:93`](../gpui/crates/shell/src/chat/controls.rs#L93), [`server.rs:123`](../src/agentd/server.rs#L123), [`server.rs:926`](../src/agentd/server.rs#L926), [`server.rs:1228`](../src/agentd/server.rs#L1228), [`server.rs:1642`](../src/agentd/server.rs#L1642), [`desktop_store.rs:609`](../crates/gitterm-core/src/desktop_store.rs#L609)

**Regression test.** Seed distinct client and agent settings. A new GPUI host preview and fresh gRPC start with partial overrides must match actual spawn flags from phone, including the shared mode. Exercise a host edit between preview and launch, remembered/configured settings, explicit Auto, and missing/refused files. The current gRPC decoder cannot inherit from the agent through this contract.

## 2. Start in the PR #487 registry

Extend `AgentPhoneHost` with a daemon-owned start callback into `LocalHost::start` / `start_recorded`. Admit the bearer, grant and workspace first. Resolve the existing agent workspace ID to its canonical host directory using the enabled workspace lookup, independent of the transcript index. The host makes the launch persistent and supplies the tool policy. Reuse the existing record, `ClaudeChatRegistry::start_local`, saved-session join and restore. Publish the single resulting chat through existing phone discovery and desktop `ListClaudeChats`. [`agent_host.rs:45`](../crates/gitterm-core/src/remote/phone/agent_host.rs#L45), [`agent_host.rs:88`](../crates/gitterm-core/src/remote/phone/agent_host.rs#L88), [`agent_host.rs:192`](../crates/gitterm-core/src/remote/phone/agent_host.rs#L192), [`server.rs:155`](../src/agentd/server.rs#L155), [`server.rs:1004`](../src/agentd/server.rs#L1004), [`local_host.rs:662`](../src/agentd/local_host.rs#L662), [`claude_chats.rs:1074`](../crates/gitterm-core/src/remote/phone/claude_chats.rs#L1074)

Reserve `session_uid` in shared start admission before spawning. Retain the initiating pairing, workspace and normalized overrides with the original resolved settings and returned chat ID in the managed record. A concurrent or repeated matching request returns the same result after authorization, even if defaults or current chat settings changed. A UID bound to different input or ownership returns conflict. Check existing records and close intents before resolving fresh defaults. Make the reservation durable before spawn so restart can recover the confirmed result or report an uncertain pending launch without spawning twice. Persisted, confirmed chats use the existing lazy restore. [`local_host.rs:22`](../src/agentd/local_host.rs#L22), [`local_host.rs:737`](../src/agentd/local_host.rs#L737), [`server.rs:2972`](../src/agentd/server.rs#L2972)

**Regression test.** Race two permitted phone POSTs with one UID, retry after defaults change, then repeat after agent restart. Assert one fresh spawn, identical identity and original settings, and a desktop attach to the same Claude session. Reusing the UID with changed overrides or a different pairing conflicts. Simulate a crash before confirmation and verify the retry cannot spawn another fresh runtime. This phone route is absent today.

## 3. Enforce phone policy and apply live settings

| Phone operation | Required authority |
| --- | --- |
| Start in `default` or `plan` | Act (or Full) plus `chat_start_grant`. |
| Change model, effort or mode to `default` or `plan` on a running chat | Act (or Full). |
| Start in or switch to `acceptEdits` | Act (or Full) plus the grant. This is the host ceiling with the auto opt-in off. |
| Start in or switch to `auto` | Act (or Full), the grant and the per-Mac agent config opt-in `phone_allow_auto_mode`, off by default. |
| Start in or switch to `bypassPermissions` or `dontAsk` | Always refused from a phone. |

Apply the ceiling to the effective mode, including inheritance. Refuse a disallowed start and return eligible alternatives. A phone attach that would wake a lazy runtime checks the recorded mode against the same ceiling before activation. Attaching to an already running chat and editing model or effort do not change its mode. Check scope, current grant, revocation, workspace admission and running state at the agent before dispatch. Capability negotiation conveys support only. [`phones.rs:53`](../crates/gitterm-core/src/remote/phone/phones.rs#L53), [`server.rs:1049`](../src/agentd/server.rs#L1049), [`config.rs:16`](../src/agentd/config.rs#L16), [`agent_host.rs:377`](../crates/gitterm-core/src/remote/phone/agent_host.rs#L377), [`claude_chats.rs:908`](../crates/gitterm-core/src/remote/phone/claude_chats.rs#L908)

`Allow { remember }` **can change mode**. The harness accepts an exact offered suggestion, and `permission_result` forwards it as `updatedPermissions`. Hide `setMode` suggestions from phone payloads and reject phone answers carrying them before claiming the prompt, even when offered and when the phone has the grant. Apply this to legacy and negotiated HTTP and socket paths, including replay. Send a plain one-time Allow for the user's one-time choice. Keep desktop answers and other existing remember validation. Route phone mode changes through the explicit setting policy above. [`claude.rs:526`](../crates/gitterm-core/src/harness/claude.rs#L526), [`claude_parser.rs:849`](../crates/gitterm-core/src/harness/claude_parser.rs#L849), [`phone_http.rs:1467`](../crates/gitterm-core/src/remote/phone/phone_http.rs#L1467)

Reuse the per-chat command gate for phone and desktop setting controls. Serialize setting requests per chat and correlate outcomes to Claude's control replies. Only confirmed events update applied settings and the existing managed record. Project options from core's Claude picker rules and the chat's standing `Ready` and settings events. Apply the initial snapshot through its sequence boundary so replay cannot regress it. Do settings I/O and record writes off the UI and event delivery paths. At 70 panes and a 10,000-event chat, a setting event touches only that chat's standing state, independent of pane and transcript counts, and redraws only its visible changed controls. Ordinary events add no settings scans, reads or notifications. [`claude_chats.rs:422`](../crates/gitterm-core/src/remote/phone/claude_chats.rs#L422), [`claude_chats.rs:611`](../crates/gitterm-core/src/remote/phone/claude_chats.rs#L611), [`claude.rs:1037`](../crates/gitterm-core/src/harness/claude.rs#L1037), [`local_host.rs:1179`](../src/agentd/local_host.rs#L1179)

**Regression tests.** Act without the grant can change model, effort and select plan, but cannot start. Exercise the full table with View, Full, revocation, removed workspace and inherited or restored modes. A fake Claude prompt with an actually offered `setMode` must hide the suggestion and reject it through HTTP and socket while leaving the prompt answerable once. Verify a rejected control leaves the applied setting intact, a desktop change reaches the opted-in phone, and reconnect after a gap shows the latest applied value. Current phone command admission accepts only send, answer and interrupt. [`phone_http.rs:1395`](../crates/gitterm-core/src/remote/phone/phone_http.rs#L1395)

## 4. Deliver the Rust bridge and iPhone controls

Extend `gitterm-mobile`'s `Client` and `ChatHandle` with typed capability, option, start and settings APIs. On iOS `app-shell`, wire the New Chat sheet in `WorkspacesView` and the settings bar beneath the reply box in `ChatView`. Show host defaults, pending and applied values, refusal reasons and read-only state. Preserve drafts and scope callbacks to the active chat. Regenerate the matching Swift bindings and XCFramework together. [`transport.rs:283`](../crates/gitterm-mobile/src/transport.rs#L283), [`transport.rs:396`](../crates/gitterm-mobile/src/transport.rs#L396), [`lib.rs:226`](../crates/gitterm-mobile/src/lib.rs#L226), [`lib.rs:484`](../crates/gitterm-mobile/src/lib.rs#L484)

**Regression tests.** A Rust phone fixture with start-only or settings-only support must enable only the corresponding operations, round-trip choice IDs and preserve the old protocol when neither capability is negotiated. An iPhone UI fixture must start with host defaults, send explicit model and mode IDs when picked, and open the returned chat. Verify settings acknowledgement and refusal preserve the reply draft and an old-agent fixture keeps the original UI. The bridge and UI lack these controls today.

Implement and verify agent/core, GPUI and UniFFI before iOS integration. Run the repo gates, GPUI checks, `cargo test -p gitterm-mobile`, the iPhone simulator tests and an isolated paired smoke test. Implementation review triggers are R2 for authorization and R4 for settings delivery or redraw wiring. Run `idle_redraw_tests::big_workspace_attention_pulse_budget` if redraw wiring changes.

## Open questions

- What retention window should terminal phone start receipts share with existing close intents? Live and restorable chats retain their UID bindings. Unresolved reservations fail closed.
- Which supported Claude versions emit a mode change on approval without a `setMode` suggestion, including plan exit? At implementation, verify with fixtures and deny a phone-authored transition whose resulting mode cannot be checked.
