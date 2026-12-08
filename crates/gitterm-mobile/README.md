# GitTerm mobile bridge (TRU-296)

A UniFFI 0.33 proc-macro library for native iOS/iPadOS. `gitterm-core` uses only
its default (empty) features: no desktop runtime, process host, git or UI toolkit.
HTTP and WebSocket use the existing Hyper/Tungstenite clients with verified
rustls/ring TLS and the platform certificate store. Tokens are sent in the HTTP
Authorization header or first WebSocket hello, never URLs or logs. The bridge
keeps only downloaded immutable recordings in the app caches directory; the native
app owns secure token storage.

## Swift API

Generated module: `GitTermCore`; FFI module: `GitTermCoreFFI`.
Rust snake_case methods become Swift lowerCamelCase. Network operations are
Swift async throws. `Client(address:token:)` is a throwing constructor.

- `parsePairingInput(address:code:) -> PairingInput(address, code)` trims input,
  reconciles a manual code with the URL fragment and strips `/pair` and the
  fragment. `PairingInputError` distinguishes invalid address, missing code and
  conflicting codes. `normalizeAgentAddress(address:)` applies the same origin
  policy without requiring a code; saved records must equal its output.
  HTTP is allowed only for `localhost`, `127.0.0.1`, `[::1]` or canonical
  Tailscale IPv4 in `100.64.0.0/10`; other hosts require HTTPS. Constructors
  reuse this policy and require an origin without pairing path or fragment.
- `pairingUrlFromAppLink(link:) -> String?` decodes `gitterm://pair?url=…`;
  validate the nested URL with `parsePairingInput` before pairing.
- `pair(address:code:deviceName:) -> Pairing(agentName, scope, token)` accepts a
  short code or a full pairing URL with the code after `#`. Address is an HTTP(S)
  origin. `device_name` is sent; protocol 1's current server ignores it and keeps
  the name assigned when creating the pairing.
- `Client.listChats() -> [ChatSummary]`: running chats plus recent stopped
  sessions, excluding recent entries already listed as running. A stopped
  entry's `id` is its session ID; running entries use the server chat ID.
- `Client.listWorkspaces() -> [WorkspaceGroup]`: workspace groups in server
  display order, including empty workspaces, followed by groups for unlisted
  workspace IDs. Chats without workspace metadata are grouped under the agent
  name; construct with `Client.withAgentName(address:token:agentName:)` using
  the name from `Pairing` (or use `Client(address:token:)` for the fallback).
- `Client.openChat(id:listener:) -> ChatHandle`: opens a running socket or reads
  a stopped session via `GET /api/history`. The listener receives complete
  `ChatSnapshot(rows, prompt, state, canReply)` values, starting with history.
- `Client.downloadRecording(id:)` and `ChatHandle.downloadRecording(id:)` return a
  local MP4 path, downloading through the authenticated phone route. Complete
  files are reused within an origin-and-credential cache namespace; partial
  downloads are removed on errors, cancellation and timeouts. Storage failures
  surface as `MobileError.Storage`.
- `ChatHandle.send(text:)`, `answer(requestId:decision:)`, `close()`.
  Decisions are `allow`, `deny`, `choose(String)`. A structured question request
  is presented one question at a time, using core's `QuestionSequence`; each
  choose advances locally, and only the complete answer is posted. Choose also
  accepts free text (including joined multi-select labels). Deny dismisses a
  question. Requests clear on the server's resolution event, not HTTP acceptance.
- Enums: `Scope(view, act, full)`, `ChatState(idle, working, needsYou, stopped)`,
  `RowKind(user, assistant, thinking, tool, subagent, notice)`,
  `RowSide(incoming, agent)`.
- `MobileError` distinguishes invalid input, connection/TLS failure, protocol
  errors, HTTP status errors, read-only/disconnected handles, and closed handles.

Callbacks run on Rust background threads; dispatch UI updates to the main actor.
Keep the handle alive; close or release it to abort its socket/reconnect task.
The listener must not retain its handle strongly (that would create a cycle).
`close()` is idempotent; a callback already executing may finish. On disconnect,
`canReply` becomes false. Reconnect uses the last applied `after_seq`, skips
already applied standing frames, and replaces history on a server-reported gap.
Network actions have a 20-second timeout (recording downloads: 180 seconds) and
are never retried automatically.
Socket failures retry with bounded backoff; protocol errors stop with a notice.
Swift errors retain their structured fields: `Server(status: UInt16, message:
String)`, `InvalidInput(message:)`, `Connection(message:)`, `Protocol(message:)`,
`Storage(message:)`, and fieldless `ReadOnly` / `Closed`. Classify HTTP failures
by `Server.status`, never by diagnostic text. Consumers must regenerate bindings
and migrate all variants together when switching from the former flat errors.

## Core projection

Wire harness wrappers decode to core `AgentEvent::Harness`; user prompts,
delegation cards/anchors and subagent timing stay `AgentEvent::Other`. History runs through core state and
`ChatModel::from_conversation`. Live events use `State::reduce(Event)`,
`State::reduce(Record)` and `ChatModel::apply_agent`, as the GPUI ingestion path
does. Mobile maps rows; it never reconstructs tool calls, text blocks, request
resolution or turn state from raw deltas.

| Core row | Mobile row |
| --- | --- |
| User / Assistant / Thinking / Tool | Same kind |
| Tool with nested subagent, Worker, Delegation | Subagent |
| Legacy Thinking | Thinking |
| Legacy Tool / ToolResult, Visual | Tool |
| Error, Status, Warning | Notice |
| Permission / Question | PromptView (core hides these transcript rows) |
| Withdrawn | Omitted (core hidden row) |

`side` is `Incoming` for owner/relayed owner prompts, GitTerm delivery cards,
and worker/delegation rows; replies, thinking, tools (including nested tool
subagents) and notices are `Agent`. `sender` is absent for owner prompts and
agent output, `GitTerm delivery` for delivery cards, and a core-derived worker
or delegation label otherwise. Core's relayed owner prompt type carries no
agent identity; the bridge does not infer one from prompt text.

`blocks` carries core-parsed GFM paragraphs, headings, nested lists, quotes, code,
tables and rules. Spans carry bold/italic/code/strike flags and HTTP(S)-only links,
including bare URLs. Images use the desktop link-text policy. `markdown` remains
for compatibility. `recording` carries strictly validated ID, label and duration
from browser recording results; transcript paths are discarded. Swift draws
these values without parsing Markdown or detecting tool results.

`id` is the core row ID (stable during live append; history replacement can
reassign IDs). `markdown` is the non-tool row body, `title` its optional title,
`detail` carries raw tool input and output (or a non-tool tooltip); tool
`markdown` stays empty and its title carries the tool name and salient input
summary. `folded` defaults every collapsible thinking and work row closed,
including running tools. Swift can render this flag without deriving tool state.
Visual rows retain core's textual body;
the bridge does not execute embedded HTML. Images and richer desktop-only cards
are outside this fixed mobile DTO.

## Build and consume

Install the Rust iOS device and arm64 simulator targets and full Xcode. From the
repository root:

```sh
scripts/build-mobile-xcframework.sh /path/to/ios-repo/Frameworks
```

The script uses `scripts/cargo.sh`, `nice -n 10`, four build jobs, release builds
and a worktree-local `target/mobile` directory by default. `CARGO_BUILD_JOBS`
overrides the job count and `CARGO_TARGET_DIR` may point outside the worktree.
The default iOS deployment target is 17.0; override `IPHONEOS_DEPLOYMENT_TARGET` to match the consuming app. It generates the matching Swift
bindings with the crate's feature-gated `uniffi-bindgen` binary, then runs
`xcodebuild -create-xcframework`. Outputs:

- `GitTermCore.xcframework`: static libraries for `ios-arm64` and
  `ios-arm64-simulator`, each with the FFI header and module map.
- `GitTermCore.swift`: add this generated source to the app target, together with
  the XCFramework. Add the Frameworks directory to framework/header search paths
  as appropriate for the Xcode project. Regenerate both outputs together.

No x86 simulator slice is included. The phone server must advertise protocol 1.
For a local-network origin, configure the native app's local-network usage
description/permission; HTTPS uses normal platform trust validation.

## Tests

`test -p gitterm-mobile` runs an in-process phone wire server with the agentd
canonical history fixture, without core/runtime or a real config directory.
Covers pairing URL extraction, catalog/history, live rows, permission resolution,
view refusal, stopped history and reconnect sequence deduplication.
