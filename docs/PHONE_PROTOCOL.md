# Phone server protocol 1 (TRU-296)

The per-user agent owns the phone listener. On first startup it imports the
desktop phone policy and pairings into its private state. Existing agent records
win on matching phone IDs, existing device tokens stay valid, and a durable
import marker prevents revoked phones from being imported again. Legacy
`phone_addr` in the agent configuration can supply an explicit bind address
during that one-time import.

GPUI routes its phone panel through the agent even while access is off or
waiting for Tailscale. Bind failures retry with backoff from 1 to 30 seconds,
logging once while waiting. The agent serves Claude chats in local workspaces
within their checkout grants.

Redeem a one-time pairing code via
`POST /api/pair`, then send `Authorization: Bearer <device token>` on API calls.
The WebSocket at `/api/ws` receives the token in its first `hello` frame.
Never put a device token in a URL. View pairings may read; act pairings may also
send, answer, and interrupt a turn. A `full` pairing currently grants the same
chat actions as `act`; future host-management routes will require `full`. The local phone panel offers `view`, `act`, and `full`.

`GET /api/chats` includes `"protocol": 1` alongside the existing `agent`, `phone`,
`running`, and `recent` fields. The socket `opened` frame also includes
`"protocol": 1`. These version the existing history payloads and native actions.
The browser continues to use its existing pages and socket commands.

## Agent host and GPUI controls

Core owns the server, registry, replay buffer and optional push watcher under
`remote::phone` (`agent-host` feature). Hosts implement `PhoneHost` for discovery,
history, attachment and command admission. Running and recent entries add a
`backend` field without changing protocol 1 (`claude`, `acp`, or native `pi`).
Existing state labels remain `idle`, `turn_running` and `awaiting_input`.

`GET /api/chats` includes `"workspaces":[{"id":"Example","name":"Example"}]`
in the host's workspace order. The agent includes uniquely named local
workspaces and uses their names as IDs. Running chats come from the agent
registry. Saved Claude history requires an agent-owned tab within the
workspace's checkout grants.

In GPUI Live mode, use **This Mac → Pair a phone… → Phone access**. Access is
off by default on a fresh install. The agent stores the flag and port in
`phone-host.json` and paired phones in `phones.json`. With the default policy it
binds an assigned Tailscale IPv4 address in `100.64.0.0/10` on port 17778.
Without that address it stays stopped and the panel explains why. Disabling
access closes the listener and attached sockets.

The panel offers `view`, `act` and `full` pairings, a URL or QR code and a short
code, and device listing and revocation. Phone sends, answers and interrupts
go through the agent's Claude registry and its command admission checks.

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

## Claude history pages

Native clients offer `chat_pages_v1` in the socket hello and in the
`X-GitTerm-Phone-Capabilities` header on history requests. For a Claude socket
the agent confirms it in `opened.capabilities` and sends the newest history
page. A saved Claude chat starts with the newest page from
`GET /api/history?session=<id>` with that header.

Paged answers add `start` and `before` to the existing history shape. `start`
is the zero-based position of the page's first event in the complete
transcript. `before` is always present. A string is the opaque continuation
for the immediately preceding page, and `null` means the transcript starts
here. The phone passes the string back as `GET /api/history?session=<id>&before=<cursor>`
with the same header. It rejects a continuation response missing `before`.
Pages contain whole top-level turns, with targets of 1 MB and 400 events.
An oversized turn is returned whole. Prompts queued into a running turn and
worker deliveries within it stay in that turn's page.

The cursor binds the session and the event at the boundary. If the history
changes at that boundary, the agent responds with HTTP 409 and
`{"error":"history_changed"}`. The phone keeps the displayed transcript
while it reloads the newest page. Loading earlier adds to the displayed
transcript and leaves the live socket's sequence cursor and pending input in
place. A socket resume from that cursor keeps the pages already displayed.

Without negotiation, Claude history uses the existing full-history shape.
Codex and other ACP chats keep their full buffered history and do not send
paging fields.

## Socket attachment and liveness

Native clients offer `chat_ready_v1` in the socket hello's `capabilities` array.
An agent that supports it includes it in `opened.capabilities`, with `runtime`, a
number naming the chat's process run (sequence numbers restart with the process).
It then sends `{"type":"ready"}` after any history and standing events and
before any sequence replay or live events. A fresh attach requests
`after_seq: null`. An `opened` frame with `gap: true` also requires fresh
history. If history cannot be read on a negotiated socket, the agent sends
`{"type":"error","message":"Could not load chat history"}` and closes.

A legacy hello receives the existing frame sequence. With a legacy agent, the
phone completes a fresh attachment at history and a cursor resume at
`opened`. It still applies a standing request it has yet to receive, even
when the request's sequence is at or before its cursor.

While opening, a large history frame that is still arriving is not a silent
connection. A reload that comes back empty for the same session is an error
and keeps the messages on screen. The phone publishes fresh history only after the applicable opening boundary.
A fresh open that drops before that boundary starts again, with a visible
error after three attempts. A chat already on screen does not count attempts
that never reached the agent, so being offline does not end it. After opening, 70 seconds without
any WebSocket frame triggers a cursor resume. WebSocket pings count as
activity. A foreground connection check sends a WebSocket ping and reconnects
unless the matching pong arrives within three seconds. The phone retains the
current transcript and pending input during reconnect and publishes the
connection state when the attachment succeeds. Both the inbound WebSocket
frame and message limits are 64 MiB.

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

For a tailnet HTTPS origin, bind the phone server to loopback. On a fresh agent
phone policy, set `"phone_addr": "127.0.0.1:17778"` in the agent `config.json`
before the first start. Enable HTTPS certificates for the tailnet, then run
these commands on the agent host:

```sh
tailscale serve --bg http://127.0.0.1:17778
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
