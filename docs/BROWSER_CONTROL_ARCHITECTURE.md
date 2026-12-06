# GitTerm V6 Browser Control Architecture

## Goal

Give Codex CLI sessions running inside GitTerm a visible browser they can inspect
and operate while debugging local applications. The user and Codex must be able
to see the same page, click around, reproduce responsive bugs, inspect browser
diagnostics, change code, reload, and verify the result.

The primary post-MVP target is the
[source-backed reference-to-Portal implementation workflow](../.plans/browser-reference-implementation-workflow.md):
an agent reads an available reference site's source to identify the exact
approved components, compares the rendered reference and Portal routes, updates
Portal using those components, and iterates with paired browser evidence.
That is the first acceptance case; the browser layer itself supports arbitrary
named source/destination or before/after targets. Workflow orchestration and
design-system provenance belong in a reusable agent skill rather than a
Portal-specific Rust workflow.

## Product Boundary

GitTerm V6 remains the host application and Codex remains the terminal agent.
This work does not adopt T3 Code, depend on the Codex desktop application, or
replace GitTerm's interface.

The existing singleton Wry WebView remains responsible for GitTerm-owned
surfaces such as agent chat, Markdown, Excalidraw, and the plans viewer. On
macOS Wry uses WebKit, so it is not the browser automation target and must not
be expanded into one for the first implementation.

## Proposed Architecture

```text
Codex CLI in a GitTerm terminal
              |
              | MCP
              v
GitTerm V6 browser-control service
              |
              | Chrome DevTools Protocol
              v
Visible Chrome window using a dedicated GitTerm V6 profile
```

GitTerm owns the browser lifecycle and connection state. The first version uses
a separate visible Chrome window because embedding Chromium into Iced would add
substantial CEF-style complexity without improving the debugging loop.

The browser controller must sit behind an adapter boundary. A later adapter may
connect through a Chrome extension when controlling explicitly authorized tabs
in the user's normal Chrome profile becomes a requirement. The dedicated-profile
adapter is the default because it is safer and more deterministic.

## T3 Code Lessons

T3 Code demonstrates a useful pattern without providing a drop-in component:

- expose focused browser operations through an authenticated MCP server;
- route tool calls through a browser broker rather than coupling tools directly
  to a window implementation;
- use Chromium debugging commands for input, console, network, accessibility,
  screenshots, and recording;
- prefer semantic/Playwright-style locators over screen coordinates;
- return screenshots together with structured page state;
- track whether the human or agent currently controls the page and interrupt an
  agent action when human input invalidates it.

Relevant upstream reference files:

- <https://github.com/pingdotgg/t3code/blob/main/apps/server/src/mcp/toolkits/preview/tools.ts>
- <https://github.com/pingdotgg/t3code/blob/main/apps/server/src/mcp/PreviewAutomationBroker.ts>
- <https://github.com/pingdotgg/t3code/blob/main/apps/desktop/src/preview/Manager.ts>
- <https://github.com/pingdotgg/t3code/blob/main/apps/server/src/provider/Layers/CodexAdapter.ts>

## Initial MCP Tool Surface

The first usable slice should provide:

- `browser_status`
- `browser_open`
- `browser_navigate`
- `browser_snapshot`
- `browser_click`
- `browser_type`
- `browser_press`
- `browser_scroll`
- `browser_resize`
- `browser_reload`
- `browser_wait_for`
- `browser_console`
- `browser_network`
- `browser_disconnect`

The source-to-destination slice extends that backward-compatible surface with:

- `browser_targets`
- `browser_target_open`
- `browser_target_focus`
- `browser_target_close`
- `browser_capture`
- `browser_record_start`
- `browser_record_stop`
- `browser_target_diagnostics`
- `browser_dom_outline`
- `browser_node_inspect`

Existing operations accept an optional named target. Calls that omit it retain
the original single-active-target behavior.

`browser_snapshot` should combine a PNG screenshot with URL, title, loading
state, visible text, interactive elements, accessibility information, recent
console errors, and recent failed network requests. Locators are preferred;
coordinates remain an explicit fallback.

## Isolation And Security

Browser automation must preserve the V4/V3 boundary established by the V4
worktree:

- store the browser profile under the V4 config root, never under V3 or the
  user's normal Chrome profile;
- use a V4-specific local endpoint and random per-process credential;
- bind control endpoints to loopback only;
- do not expose cookies, passwords, or unrestricted browser storage as tools;
- annotate mutating MCP tools accurately and keep read-only inspection tools
  separate;
- show when the agent controls the browser and provide an immediate disconnect;
- serialize actions per tab and treat human input as an interruption boundary;
- never silently fall back to a personal Chrome profile.

## Delivery Phases

1. Launch a visible Chrome instance with a persistent V4 profile and establish a
   reliable DevTools connection.
2. Implement status, navigation, snapshot, click, type, reload, and responsive
   viewport controls.
3. Add console and network diagnostics plus deterministic waiting.
4. Wire the browser tools into Codex CLI through an authenticated local MCP
   endpoint managed by GitTerm.
5. Add GitTerm UI for browser status, open/focus/disconnect, and evidence
   screenshots or recordings.
6. Add the source-backed reference-to-Portal workflow: named targets, paired
   evidence, DOM and computed-style inspection, deeper console/network
   diagnostics, and explicit read-only access to reference source.
7. Evaluate an optional extension adapter only after the dedicated-profile
   workflow has been used on real projects.

## Phase 4 Integration

GitTerm reserves an ephemeral `127.0.0.1` Streamable HTTP endpoint during app
startup and protects every MCP request with a random per-process bearer token.
The token remains in memory and is inherited only by local GitTerm terminals;
it is not logged or written to a config file.

Claude Code presets receive the same server through
`browser_mcp::configure_claude_command` — a per-run `--mcp-config='{…}'`
(bearer header expanded by Claude from `GITTERM_V6_BROWSER_MCP_TOKEN`) with the
read-only inspection tools pre-approved via `--allowedTools`; mutating tools
still prompt. pi attaches through the `gitterm-mcp` extension in
`pi-extensions/`.

When GitTerm launches a local Codex preset, it adds per-run `--config`
overrides for the MCP URL, bearer-token environment variable, write-tool
approval policy, and tool timeout. The persisted preset command remains
unchanged, and GitTerm does not edit user or project Codex configuration.
Remote-agent sessions do not receive the local browser endpoint.

GitTerm's generated zsh integration applies the same overrides when a user
starts `codex` manually from a local GitTerm terminal. The wrapper exists only
inside that terminal environment and reads the endpoint and token from inherited
environment variables, so the bearer token is still never written to disk.

The MCP server exposes the initial tool surface plus
`browser_disconnect`. Read-only annotations are limited to status, snapshot,
wait, console, and network inspection; browser lifecycle and interaction tools
are annotated as mutating.

## Phase 5 Integration

GitTerm's workspace bar reads shared in-memory browser telemetry so agent MCP
operations are visible while they run and briefly after they complete. MCP tool
calls are serialized before publishing activity, keeping the displayed
operation aligned with the browser controller's action order.

A successful browser capture retains a small bounded set of labeled PNGs and
metadata in process memory. Recapturing the same target, label, capture mode,
and viewport replaces that entry without discarding evidence for other targets.
The in-app evidence workbench pairs the best matching captures from two targets
and shows target identity, label, page title, sanitized URL, viewport, capture
mode, and diagnostic counts. Evidence is not written to disk or restored across
app launches; replay and a persistent screenshot evidence history remain out
of scope.

`browser_record_start {label, target?}` records only a calling chat's target
using a dedicated CDP `Page.startScreencast` connection (JPEG, at most 1280px
wide). Frames are acknowledged and written immediately to a private disk
directory with their CDP timestamps. One recording may run per target; it
automatically stops and saves at ten minutes, on target closure, or when its
chat browser session ends. `browser_record_stop {target?}` stops it explicitly.

The recorder finds ffmpeg on PATH or in `/opt/homebrew/bin` or `/usr/local/bin`,
then encodes real frame durations into H.264/yuv420p MP4 with even dimensions
and `+faststart` for iOS AVPlayer. Files are atomically renamed into the supplied
GitTerm config root: `recordings/<id>.mp4` and `<id>.json`, where the random id
is 16 lowercase hex characters. Directories are mode 0700 and files 0600 on
Unix. Successful encoding removes the temporary frames; errors (including
missing ffmpeg) name and retain the directory, JPEGs, timestamp journal and
metadata for recovery. No Rust video encoder is used.

The metadata contract is exactly
`{"id","label","page_url","started_unix_ms","duration_ms","width","height","frames"}`
(the final four values are numeric). The successful stop result contains one
text JSON object, consumed by the separate phone playback task:
`{"recording":{"id":"<id>","label":"<label>","duration_ms":0,"path":"<absolute mp4 path>"}}`.

## Phase 6 Structural Inspection

`browser_dom_outline` returns at most 300 meaningful visible nodes to a maximum
depth of 16. Each node includes its nearest retained parent, document-scoped
node reference, semantic identity, bounded text/classes, accessibility state,
and viewport bounds. References remain stable only for the current document and
fail loudly after navigation or reload.

`browser_node_inspect` accepts either one of those references or a strict
semantic/CSS locator. It returns a fixed allowlist of layout, flex, grid,
spacing, typography, color, border, shadow, visibility, and transform styles,
plus at most 50 sanitized attributes and a 10,000-character sanitized
`outerHTML` excerpt. Password and hidden-input values, token-like attributes,
inline styles, source sets, and URL credentials/query/fragment data are omitted
or redacted. The tool does not expose arbitrary JavaScript evaluation.

## Acceptance Scenario

From a Codex terminal in GitTerm, start a local application, ask Codex to open
its detected localhost URL, resize to desktop and mobile widths, inspect the
rendered page, click through the workflow, identify a console or network error,
edit the application, reload, and verify the fix while the user watches the same
visible Chrome window.
