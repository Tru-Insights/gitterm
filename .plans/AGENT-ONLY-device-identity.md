# TRU-150 · Device identity before Stage 4

Design for R2 review against the Agent-only master plan at `dcf7b315`
(Principal model, Store handoff and Stage 4). Ship verified admission before
enabling durable presentation records. The owning agent resolves the identity
for every request. A device is an enrolled app installation within an agent
installation and an authority domain. Device possession and operation authority
are checked separately.

## Current boundaries

- gRPC admits the configured shared bearer, or loopback plus the agent's own
  token. Owner operations also call `is_local`. The local token file is checked
  for ownership and mode on Unix. (`src/agentd/server.rs:262–269,1756–1793`,
  `src/agentd/local_host.rs:1388–1434`)
- Task/browser MCP proxy and backend bearers have their own admission and
  callers. Keep their existing operation scopes and apply the master plan's
  authority checks to indirect calls. MCP credentials can neither enroll a
  device nor select presentation state. (`src/agentd/mcp_proxy.rs:49–82,91–124,136–153`)
- `PhoneRegistry` already mints a UUID and token on code redemption, stores
  the token digest in `phones.json`, and returns the row and its action scope
  after bearer verification. HTTP uses that bearer and WebSocket uses its
  first frame. The existing revocation signal closes sockets. Reuse the agent's
  one authoritative registry and its existing handoff.
  (`crates/gitterm-core/src/remote/phone/phones.rs:51–65,380–458,493–528`,
  `crates/gitterm-core/src/remote/phone/phone_http.rs:180–205,1105–1115,1161–1171`,
  `src/agentd/phone_http.rs:54–65,117–129`)

## Enrollment and admission

| Client | Enrollment and stable identity | Proof and authority |
| --- | --- | --- |
| Local GPUI | On first Live enrollment the agent verifies loopback and its own token and mints a random desktop UUID. Store the credential in OS-protected client storage under the agent installation identity. Subsequent starts reconnect with it. | Device bearer on the local path pinned by the installer. Owner-only GUI operations additionally require the current host owner token on that path. An owner-token-only bootstrap or operator action cannot access a view record. |
| Remote GPUI | The mini's local owner issues a short-lived, one-use invite bound to that installation, desktop kind and the existing remote principal's grants. The laptop redeems it with the existing remote bearer over the verified remote connection. The mini mints a desktop UUID for that registration. | The device bearer proves this enrollment. Re-evaluate the bound remote grants and catalog containment on each operation. Loopback via a tunnel or relay has the same remote ceiling. Reconnect after an address change only when the pinned installation still matches. |
| Paired phone | Use existing pairing redemption and `PhoneRecord.id` on the owning agent. Already-paired phones keep that ID and token at upgrade. | Authenticate the existing token with `PhoneRegistry` and use its returned ID, kind and current scope. Phone proof confers only the existing phone grants and an explicitly allowed phone presentation projection, if one ships. |

Use OS-generated 256-bit random desktop secrets. Use non-syncing OS credential
storage keyed by agent installation and enrollment class. The caller saves
pending secret material before enrollment and sends it on the protected channel.
The agent stores a verifier, checks it in constant time, and derives the
device context in the admission layer. A UUID in the credential can speed
lookup. The secret proves the binding. Reject duplicate/conflicting credentials
and any supplied device selector on presentation APIs. The record key comes
from trusted request context. A label, hardware ID, pairing reference or
bare shared bearer never selects a device record.

Bind receipts to the installation, operation, authenticated actor and request
ID, plus input identity. Enrollment saves registration and invite consumption
in one commit. After a lost reply, the same authorized enrollment request must
prove possession of the pending secret to receive the original ID. An expired
or spent invite cannot create a registration. Recheck revocation before
returning any enrollment receipt. Rate-limit invite redemption and bound
pending entries. Use typed credential classes so a phone, an MCP caller or a
remote desktop credential cannot cross ingress or obtain owner authority.

Use authenticated encryption for remote device or phone credentials and
enrollment, including any proxy hop that carries them. Pin the installation's
TLS peer or use an authenticated encrypted tunnel whose protected destination
is pinned to that installation. Confirm the pin through trusted setup before
sending any credentials. The agent keeps its stable installation ID in the
agent root. The authenticated Handshake must also match that ID. Replacing an
installation requires explicit trust setup. Only a replacement taking over
the same root and transport identity keeps the enrollment. A clone must
get a fresh identity and no copied device grants. For local GPUI, provision the
peer pin through owner-private installation state. Today's remote client
supports HTTPS with trusted roots
and the agent listener itself is plain gRPC
(`crates/gitterm-core/src/remote/client.rs:1148–1185`,
`src/agentd/server.rs:1756–1779`). Require a protected ingress for this
capability. An ordinary direct remote HTTP endpoint needs updating before it
can carry it. Never forward the owner token through a proxy or mirror.

### Rotation, revocation and recovery

- Rotate with current proof and a pre-saved replacement secret. Atomically
  replace the verifier and advance its generation while keeping the ID and
  scope. Cancel old-generation streams. After a lost success reply, the new
  proof can retrieve the matching rotation receipt. The old credential stops
  authorizing requests at commit. For phones, extend the existing registry and
  routes additively to rotate that same token and ID.
- Revoke on the owning agent. Serialize durable revocation with admission
  state changes, invalidate the generation, cancel open streams and ephemeral
  grants derived from it, and recheck queued work before committing or
  releasing data. After revocation a device credential can read nothing,
  including its view, shared data and old receipts. Clear the client's stale
  projection on auth denial and discard queued view patches. Data already
  delivered is outside server control. Report a failed durable revoke as an
  error, deny it in the running service, and require a durable retry before
  claiming restart safety. Current phone revoke already cancels in process
  but may fail to persist (`crates/gitterm-core/src/remote/phone/phones.rs:493–513`).
- A client with a revoked or lost credential stops and offers explicit
  enrollment on that host. Use a fresh ID and view. Leave the old record
  inaccessible and available for an explicitly approved recovery procedure.
  Owner/bootstrap and shared/MCP credentials retain their own independent
  meanings. Never retry a device operation through them. A lost device that
  separately held such a credential also requires revoking or rotating it.

## State keys

| Key and access | Examples |
| --- | --- |
| Installation, principal, client kind, device ID, with optional workspace/tab UID | Theme, fonts, chat width, sidebar and console geometry, dock placement and visibility, last active workspace/tab and overview focus. A local mirror's presentation belongs to the local device and mirror UID. A remote device record on the mini uses the mini's authorized IDs. Keep scroll, hover, filters and unsent drafts in memory by default. If an existing flow requires draft recovery, key by device and tab. |
| Installation and principal or grant | Catalog/repo access, connection credential authority and phone scopes. Keep secrets in the owner-authorized credential store, separately from redacted connection snapshots. The principal determines which host-wide session, workspace and Work records are visible. A second device under one principal gets independent presentation. |
| Installation-wide application state, with resource identity where applicable | Shared settings policy, profiles, default providers, permissions, notifications and STT. Catalog members and durable session order, terminal descriptors and park/close intent are shared through the owning catalog and registry. Connection definitions and Work notes/title data are host-owned. Review viewed marks are shared among authorized viewers of the same checkout, file and content identity. Keep the agent's installation/network config distinct. |

Today `settings.json` mixes fonts/theme/geometry with launch presets and
operating policy. `workspaces.json` mixes selection indices with workspace
and session records. GPUI layout files combine `regions`, dock topology and
terminal inventory. Overview focus is currently folder-keyed. Review viewed
marks already key on checkout, file and content. (`crates/gitterm-core/src/settings.rs:549–631`,
`crates/gitterm-core/src/workspace_config.rs:10–24,165–195`,
`gpui/crates/shell/src/layout.rs:33–49,107–129,223–248,260–284`,
`gpui/crates/shell/src/work_background.rs:347–407`,
`crates/gitterm-core/src/review/viewed.rs:20–29,108–120`)

## One handoff and one claim

1. Resolve the legacy desktop and GPUI layout roots from the owning
   installation and the verified Stage 3 activation. Validate source identity
   and isolation, drain Live/Preview and shutdown writers and any external
   Work writer, and hold the store locks or verified writer drain through
   activation. Current Live uses desktop state and the non-sample GPUI layout
   root, and has a shutdown drain.
   (`gpui/crates/shell/src/lib.rs:6235–6272`,
   `gpui/crates/shell/src/preview.rs:50–67`)
2. Final-read each Stage 4 source once into the agent root, splitting mixed
   sources in the same import. Stage and validate projections and activate each
   store atomically with its source identity, schema version and resumable
   receipt. A failed import leaves the store inactive. Use the Stage 3
   catalog's retained selection and UID data for `workspaces.json`; reuse its
   embedded remote references. Reconcile layout inventory to existing
   catalog/session IDs without launching sessions. Honor
   `remote-agents.json` ahead of embedded copies and preserve legacy
   `remotes.json`, profile and credential references. Share Work note paths
   under the agent writer and revision checks. Leave agent stores in place,
   including `phones.json` from the phone handoff. Historical sources stay
   outside active lookup after activation. (`crates/gitterm-core/src/remote/config.rs:41–72`,
   `src/config.rs:2088–2092`, `crates/gitterm-core/src/workspace_settings.rs:64–77`,
   `gpui/crates/shell/src/work_background.rs:35–51,229–256`)
3. Stage the desktop presentation as an unclaimed, private projection.
   Use the old workspace keys and rename aliases, then match uniquely to
   Stage 3 workspace/tab UIDs. Resolve index-derived tab keys against the
   imported source order. Preserve opaque fields, external references,
   and unmatched or ambiguous layouts in restricted recovery data. Seed
   selection by UID from the imported order, and resolve folder-keyed focus
   only on a unique match. Use Live settings for sidebar/console geometry and
   typography over conflicting layout regions. In isolated Preview preserve
   the newest divider rule and layout font overrides. Apply the existing
   legacy scalar font transform, split font defaults and first-launch
   settings precedence. Preserve the underlying inputs even when precedence
   resolves a conflict. (`gpui/crates/shell/src/workspace_config.rs:74–93,150–156,1044–1048`,
   `gpui/crates/shell/src/layout.rs:384–402,620–636`,
   `gpui/crates/shell/src/view_preferences.rs:48–89`,
   `gpui/crates/shell/src/lib.rs:941–956`, `gpui/crates/shell/src/theme.rs:139–151`,
   `src/config.rs:1551–1556,1595–1649`)
4. The first admitted Live local GPUI device on the matching installation
   claims the seed on its initial presentation open, after required source
   receipts activate. Commit the claim marker, view and receipt together
   before enabling its patches. Concurrent eligible devices get one winner
   and independent defaults for the others. A retry resumes the same claim
   without overwriting later edits. The installation's configured source set
   and server-assigned local desktop class determine eligibility. Remote
   desktops, phones and Preview cannot claim the Live seed. Interactive
   Preview has its own isolated service and seed, and fixture Preview uses memory.
   Revocation or reinstall never reopens a consumed seed automatically.

## Storage, wire and rollout

Use the existing separate agent root (`src/bin/gitterm-agent/main.rs:189–201`).
Keep owner-private desktop verifiers, invite state and revocation generations
separate from view records and migration receipts. Phones use the existing
registry. Version the stores, bound receipts, preserve unknown fields, and
serialize durable changes atomically off the UI thread. Secrets and
verifiers stay out of snapshots, logs and state exports.

Add capability flags to the existing v6 Handshake response
(`proto/gitterm/agent/v6/agent.proto:53–74`) for desktop identity and Stage 4
presentation. Propose additive desktop operations for invite, enrollment,
rotation and owner revoke, plus a self presentation snapshot and revisioned
field patch with request ID. Keep device proof in typed authorization
metadata. For local owner GUI operations carry the owner proof separately
and require both. Add phone rotation through the existing phone API and
advertise it there independently. Read-only phones may save only their own
explicitly enabled presentation fields. Authenticated resource filters apply
to all returned workspace and tab references. Presentation apply never
launches, parks or closes a session.

Land additive admission before activation. Old clients retain supported
legacy RPCs without access to device records, and any surviving legacy
writes address only historical roots. A new client against an old agent
shows **Update agent** for missing Stage 4 capabilities. Agent outage can
retain the last acknowledged projection in memory as stale. Auth denial
clears it. Fence older agents from the active root at installer/service
activation and require a compatible binary for recovery from that root.
Recovery uses the active receipts. Save settled patches only, publish only
to the affected device projection, and keep hidden views idle.

## Regression tests required before each change

Write each case against the prior implementation and record its failing
assertion before the corresponding change. Include a successful authorized
control so an absent or disabled endpoint cannot pass a denial test.

1. Enrollment/admission fixture with two local clients, a remote client and
   an already-paired phone. Verify stable IDs across restart, one-use invite
   and lost-response retry, and rejection of a bare ID, wrong host/kind, shared
   bearer, MCP credential and cross-device target. Assert no device secret
   reaches a replacement peer or an unprotected remote ingress. Exercise
   remote and phone grants through loopback and owner-only settings/connections.
2. Rotate on each ingress with a lost reply. Verify the prior credential and
   stream terminate, the new credential reaches the same ID, no queued write
   or outbound data passes a committed revoke, and restart preserves denial.
   Inject revocation storage failure and verify the operator sees failure
   until durable retry. Re-enroll and assert a new ID with defaults.
3. Import fixtures with conflicting Live/Preview seeds, scalar/split fonts,
   legacy selection and focus, aliases, ambiguous keys and unknown fields.
   Interrupt before activation and after claim commit, race two local
   claimants and attempt remote/phone claims. Assert one winner, no second
   import of the Stage 3 catalog or phone store, and no extra process launch.
4. Run mixed binaries with isolated roots. Verify old writers cannot affect
   active records, an agent downgrade cannot take the active root, new/old
   capability handling, phone scope compatibility,
   independent concurrent view patches and idempotent receipt replay across
   reconnect. At 70 panes and 10,000 chat events, assert zero presentation
   writes from chat events or resize frames and one scoped publication for a
   settled patch. Run the standing 71-pane idle budget if update wiring changes.

## Owner decisions before implementation

- **Who approves remote enrollment, and which ingress ships first?** Require
  the mini's local owner to issue each invite. Support verified HTTPS or an
  authenticated encrypted tunnel, with a pin confirmed during trusted setup.
- **When should seed claim be automatic?** Claim for the first verified Live
  GPUI device when Stage 3 identifies one source set. Require an owner
  choice for ambiguous source roots and leave ambiguous entries recoverable.
- **Should re-enrollment recover the old view?** Start fresh. Preserve revoked
  records under the agent's restricted recovery policy and require a separate
  owner-approved recovery action for a deliberate restore.
- **When should phone presentation and administration change?** Ship desktop
  presentation first. Keep existing phone pairing and scopes, and resolve any
  change to remote phone administration in the phone-policy cutover. When a
  phone view is needed, reuse its pairing ID and grant its own presentation fields.
