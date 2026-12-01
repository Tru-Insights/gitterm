# Phone server protocol 1 (TRU-296)

The agent serves the phone web app and native API on the phone port (by default,
the agent port plus one: 8798). `--phone-addr HOST:PORT` overrides it and
`--phone-addr off` disables it. Pairing is unchanged: redeem a one-time code via
`POST /api/pair`, then send `Authorization: Bearer <device token>` on API calls.
The WebSocket at `/api/ws` receives the token in its first `hello` frame.
Never put a device token in a URL. View pairings may read; act pairings may also
send, answer, and interrupt a turn.

`GET /api/chats` includes `"protocol": 1` alongside the existing `agent`, `phone`,
`running`, and `recent` fields. The socket `opened` frame also includes
`"protocol": 1`. These version the existing history payloads and native actions.
The browser continues to use its existing pages and socket commands.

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

Both routes require an act pairing and accept JSON with the same validation and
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
