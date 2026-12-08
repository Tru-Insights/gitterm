# Phone server protocol 1 (TRU-296)

The agent phone listener is off by default (`phone_addr` absent or `"off"`).
To move this Mac's phone service from GPUI to the per-user agent, set
`"phone_addr": "app"` in the agent configuration and restart the agent. It uses
GPUI's `phone-host.json` enabled flag and port and the same assigned Tailscale
IPv4 address. The additive `phone_host` capability transfers ownership even
while access is off or waiting for Tailscale. GPUI releases its listener and
routes its phone panel through the agent. Bind failures retry with backoff
(1 second to 30 seconds), logging once while waiting.

The agent copies desktop pairings once into its private `phones.json`, merging
by phone id with existing agent records winning. Device tokens do not change.
The source file is untouched for rollback; the durable import marker prevents
revoked phones from being imported again. Rollback is `"phone_addr": "off"`
and an agent restart; GPUI resumes local serving after the next handshake.
Pairing/revocation changes made on the agent do not update the rollback file.
The agent serves its own Claude chats only, within enabled local workspaces;
app-hosted chats and other Macs' mirrors are excluded.

`--phone-addr HOST:PORT` remains available for an explicit address (for example,
an isolated loopback test). Pairing is unchanged: redeem a one-time code via
`POST /api/pair`, then send `Authorization: Bearer <device token>` on API calls.
The WebSocket at `/api/ws` receives the token in its first `hello` frame.
Never put a device token in a URL. View pairings may read; act pairings may also
send, answer, and interrupt a turn. A `full` pairing currently grants the same
chat actions as `act`; future host-management routes will require `full`. The local phone panel offers `view`, `act`, and `full`.

`GET /api/chats` includes `"protocol": 1` alongside the existing `agent`, `phone`,
`running`, and `recent` fields. The socket `opened` frame also includes
`"protocol": 1`. These version the existing history payloads and native actions.
The browser continues to use its existing pages and socket commands.

## GPUI host

Core owns the server, registry, replay buffer and optional push watcher under
`remote::phone` (`runtime` feature). Hosts implement `PhoneHost` for discovery,
history, attachment and command admission. Running and recent entries add a
`backend` field without changing protocol 1 (`claude`, `acp`, or native `pi`).
Existing state labels remain `idle`, `turn_running` and `awaiting_input`.

GPUI's `GET /api/chats` also includes `"workspaces":[{"id":1,"name":"Example"}]`
in the current workspace-bar order. Each running/recent entry includes
`"workspace":{"id":1,"name":"Example"}` from its native tab's owning workspace
in the core catalog (not inferred from its working directory). IDs are GPUI's
runtime workspace IDs and names follow renames; clients must refresh after a
host restart. A recent chat may belong to a workspace currently off the bar.
The agent also includes workspace metadata, using its local workspace names as
IDs. It excludes remote workspaces, ambiguous names and workspaces without
`run_chats_in_agent`. Saved history additionally requires an `agent_local`
Claude tab; running chats must belong to the agent registry.

In GPUI Live mode, use **This Mac → Pair a phone… → Phone access**. Access is
off by default. GPUI stores the flag and port in `phone-host.json`, and paired
phones in `phones.json`, in its V6 configuration root. It never stores these
options in `settings.json`. When enabled it binds only an assigned Tailscale
IPv4 address in `100.64.0.0/10`, on port 17778 by default. Without that address
it stays stopped and the panel explains why. Toggle access to retry after
connecting Tailscale. Disabling access closes the listener and attached sockets.

The panel offers `view`, `act` and `full`, the same URL/QR and short code as the
agent panel, and device listing/revocation. GPUI serves only its local native
chat runtimes. Terminal-backed sessions, including Codex CLI, CLI presets and
pi resumed in a terminal, are absent from listings, history and input targets.
Recent indexed history requires a saved native tab identity. ACP's active
history comes from the same native transcript used by GPUI.

Phone send, answer and interrupt use GPUI's composer and identity-bound
Allow/Deny admission, including their validation and delivery outcomes. Edited
tool inputs are refused because the native Allow path does not offer input
editing. GPUI sends no APNs requests; the shared ingestion watcher remains
available for a later configured sender.

## History schema

`GET /api/history?session=<Claude session id>` returns
`{"session_id":"…","events":[…]}`. The socket's initial history frame is
`{"type":"history","events":[…]}`. Both use the same ordered array of chat-page
payloads. Native clients read this schema under protocol 1; there is no alternate
history format or `format=events` option.

Each array element is one of:

- A harness wrapper: `{"kind":"harness","event":{"type":"text_delta","data":"…"}}`.
  `event` is the serialized `HarnessEvent` (`src/harness`, backed by
  `crates/gitterm-core/src/chat/types.rs`), including nested `subagent_event`
  events. Keep the wrapper. The event's `data` shape depends on its `type`.
- A user prompt: `{"type":"user_prompt","text":"…"}`. Delivery prompts may
  additionally include the existing `delivery` object.
- Subagent timing: `{"kind":"subagent_started_at","id":"<parent tool use id>","at_ms":1767225600000}`,
  immediately following a subagent `turn_started` whose transcript timestamp is
  known. `at_ms` is Unix milliseconds. Missing or invalid timestamps produce no
  timing marker.

History is rendered transcript state, rather than a sequence-numbered socket
replay. Live socket events remain
`{"type":"event","seq":1,"redelivered":false,"event":{"kind":"harness","event":{"type":"…","data":{}}}}`.
Standing events on attach have `redelivered:true`; reconnects retain the existing
sequence and gap behavior. Neither history nor redelivery triggers a push.

## Native actions

Both routes require an act or full pairing and accept JSON with the same validation and
`RuntimeDecision` schema as the socket:

- `POST /api/chats/{chat_id}/send` with `{"text":"…"}`. The server creates the
  message UUID; text must be nonblank and at most 64 KiB.
- `POST /api/chats/{chat_id}/answer` with
  `{"request_id":"…","decision":{"kind":"allow"}}`. Other decision variants
  (`deny`, `answer_question`, and their fields) are defined by `RuntimeDecision` in
  `crates/gitterm-core/src/chat/types.rs`. A request can be accepted only once
  across clients, even before the harness confirms resolution.

Success is HTTP 200 with `{"ok":true}`. Errors include 401 for an unpaired or
revoked token, 403 for view scope, 404 for an unknown chat or one that is no longer running,
400 for invalid input, 409 for an already answered request, and 500 when the
process cannot accept the command. Authentication throttling still applies.

## Push registration and agent configuration

Any paired phone may call `POST /api/devices/push` with:

```json
{"apns_token":"<hexadecimal device token>","environment":"sandbox","notify":["needs_you","finished","failed","stopped"]}
```

`environment` is `sandbox` or `production`; `notify` selects event kinds (an empty
array opts out). A registration replaces the phone's previous registration.
Success is HTTP 200 with `{"ok":true}`. Invalid fields return 400 and leave the
old registration intact. The token and preferences live on that phone's record
in the agent's `phones.json`, written atomically with mode 0600. Older files
without a registration still load. Revocation removes the entire record and
cancels pending delivery to that phone.

The agent config file accepts an optional `apns` object with `p8_path`, `key_id`,
`team_id`, and `bundle_id` (the native application's APNs topic). Supply local
values outside the repository. `p8_path` names a PKCS#8 ES256 `.p8` private key;
the file must have mode **0600**. Credential permission validation currently
requires Unix. Malformed or incomplete agent config fails startup with a
location-only diagnostic that does not echo credential values. Invalid configured credentials fail phone-server setup; an absent
`apns` object leaves the web app working, makes no push requests, and logs once
that pushes are disabled.

The sender uses HTTP/2 with verified TLS and `h2` ALPN. Its ES256 provider JWT is
reused for 30 minutes, refreshed before the next send, and never persisted.
Requests expire immediately (`apns-expiration: 0`). Delivery is best effort,
with a 15-second timeout per phone and no retries. Tests inject a fake sender.
See Apple's [token-based authentication](https://developer.apple.com/documentation/usernotifications/establishing-a-token-based-connection-to-apns)
and [APNs requests](https://developer.apple.com/documentation/usernotifications/sending-notification-requests-to-apns).

One watcher observes original events from all hosted chats:

| Original event | Push kind |
| --- | --- |
| Permission/question `runtime_request` raises needs-you | `needs_you` |
| `turn_completed`, Completed | `finished` |
| `turn_completed`, Failed | `failed` |
| `turn_completed`, Interrupted | none |
| `process_exited` | `stopped` |

Needs-you inherits the desktop's `NeedsYouNotifier`: the first five seconds of
watcher startup consume transitions silently, a standing reason never repeats,
and a cleared/re-raised reason for the same chat is suppressed for 60 seconds.
A second chat has its own transitions. Every push contains `chat_id`, `kind`,
`aps.alert.title` with a fixed generic title, `aps.mutable-content: 1`, and
`aps.thread-id` equal to `chat_id`.

A `needs_you` push also contains top-level `request_id`, the pending runtime
request id accepted by `POST /api/chats/{chat_id}/answer`, and `aps.category`:
`GT_PERMISSION` for a permission request or `GT_QUESTION` for a question. If
several requests are pending, it identifies the oldest pending request.
For example, a permission push is:

```json
{"chat_id":"chat-1","kind":"needs_you","request_id":"permission-1","aps":{"alert":{"title":"GitTerm needs your input"},"mutable-content":1,"thread-id":"chat-1","category":"GT_PERMISSION"}}
```

The `finished`, `failed`, and `stopped` pushes omit both `request_id` and
`aps.category`; their titles are respectively `GitTerm turn finished`,
`GitTerm turn failed`, and `GitTerm chat stopped`. Pushes never include chat
text, repository names or paths, prompts, questions, tool inputs, or error details.

## HTTPS with Tailscale Serve (manual)

For a tailnet HTTPS origin, bind the phone server to loopback
(`--phone-addr 127.0.0.1:8798`), enable HTTPS certificates for the tailnet, then
run these commands yourself on the agent host:

```sh
tailscale serve --bg http://127.0.0.1:8798
tailscale serve status
```

Open the HTTPS URL reported by Serve on the phone. The app uses relative URLs
and supports the HTTPS WebSocket upgrade. Pair on that origin; an existing HTTP
origin's browser storage does not transfer. Pairing and bearer-token checks
still protect every data route. Serve's tailnet access rules apply; this is not
Tailscale Funnel and does not publish the phone server to the public internet.
GitTerm does not install or reconfigure Serve. See the
[Tailscale Serve reference](https://tailscale.com/docs/reference/tailscale-cli/serve)
for prerequisites and managing an existing Serve configuration.

### Recording playback (additive, protocol 1)

`GET /api/recordings/{id}` requires the same `Authorization: Bearer <device token>`
as other data routes. View, act and full scopes can read recordings. IDs must
match `^[0-9a-f]{16}$`; invalid IDs return 400, unpaired/revoked credentials 401,
and missing recordings 404. The host resolves only `<config root>/recordings/{id}.mp4`;
transcript `path` values are never used.

Successful responses use `Content-Type: video/mp4`, `Content-Length`, and
`Accept-Ranges: bytes`. A single `Range: bytes=start-end`, `bytes=start-`, or
`bytes=-suffixLength` returns 206 with `Content-Range`. Unsatisfiable, malformed,
or multipart ranges return 416 with `Content-Range: bytes */<length>`.

A successful tool whose name ends in `browser_record_stop` can expose a recording card from its exact JSON result:
`{"recording":{"id":"0123456789abcdef","label":"Demo","duration_ms":2500,"path":"/host/recordings/0123456789abcdef.mp4"}}`.
Core validates and projects only ID, label and duration. The mobile bridge downloads
through the authenticated route into the app caches directory, reusing complete
files by immutable ID within an origin-and-credential namespace. Failed downloads
are never published as complete files; clearing app caches causes a fresh download.
