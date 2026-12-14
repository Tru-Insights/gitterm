# TRU-150 · Device identity before Stage 4

Design for R2 review against the Agent-only master plan at `dcf7b315`
(Principal model, Store handoff and Stage 4). Ship verified admission before
enabling durable presentation records. The owning agent resolves the identity
for every request. A device is an enrolled app installation within an agent
installation and an authority domain. Device possession and operation authority
are checked separately.

## Current boundaries

- gRPC admits the configured shared bearer, or loopback plus the agent's own
  token. Owner operations also call `is_local`. For the master plan's Principal
  model, the current references are `src/agentd/server.rs:1764–1773` for transport
  admission and `src/agentd/server.rs:262–269` for owner authority. The local token
  file is owner-private (0600 when created on Unix).
  (`src/agentd/local_host.rs:1388–1434`)
- Task/browser MCP proxy and backend bearers have their own admission and
  callers. Keep their existing operation scopes and apply the master plan's
  authority checks to indirect calls. MCP credentials can neither enroll a
  device nor select presentation state. (`src/agentd/mcp_proxy.rs:49–82,91–124,136–153`)
- `PhoneRegistry` already mints a UUID and token on code redemption, stores
  the token digest in `phones.json`, and returns the row and its action scope
  after bearer verification. HTTP uses that bearer and WebSocket uses its
  first frame. The existing revocation signal closes sockets. Reuse the agent's
  authoritative registry and its existing handoff. Phone ingress and transport
  stay as shipped, with no new TLS or authenticated encryption in Stage 4.
  (`crates/gitterm-core/src/remote/phone/phones.rs:51–65,380–458,493–528`,
  `crates/gitterm-core/src/remote/phone/phone_http.rs:180–205,1105–1115,1161–1171`,
  `src/agentd/phone_http.rs:54–65,117–129`)

## Enrollment and admission

| Client | Enrollment and stable identity | Proof and authority |
| --- | --- | --- |
| Local GPUI | On first Live enrollment the owner-authenticated local channel mints a random desktop UUID. The client saves its credential in OS-protected storage under the agent installation ID and reconnects with it. | A verified device bearer on that channel selects the view record. Owner-only GUI operations additionally require the current local owner proof. An owner-token-only caller can bootstrap or perform narrowly scoped owner operations. Deny it a view snapshot, patch or stream. |
| GPUI viewing a remote mirror | Enroll with its own local agent. The local device's view uses the local mirror UID. | The remote shared bearer and its grants authorize existing remote data operations. Master plan Stage 7 moves remote subscriptions to the local agent. Remote desktop enrollment, mini-side desktop records, invitations and TLS ingress for remote enrollment are deferred. |
| Paired phone | Use existing pairing redemption and `PhoneRecord.id` on the owning agent. Already-paired phones keep their IDs and tokens at upgrade. | Authenticate the existing token with `PhoneRegistry` and use its returned ID, kind and current scope. Any future phone view uses the existing pairing ID and a separately allowed presentation projection. |

Use OS-generated 256-bit random desktop secrets. Use non-syncing OS credential
storage keyed by agent installation and enrollment class. The caller saves
pending secret material before enrollment and sends it on the authenticated
local channel. The agent stores a verifier, checks it in constant time, and
derives the device context in the admission layer. A UUID can speed lookup.
Reject duplicate/conflicting credentials and any caller-supplied device selector
on self presentation APIs. A label, hardware ID, pairing reference or bare
shared bearer cannot select a record. Keep phone, desktop and MCP credential
classes distinct.

Bind receipts to the installation, operation, authenticated actor, request ID
and input identity. After a lost reply, the same authorized enrollment request
must prove possession of its pending secret to receive the original ID.
Recheck revocation before returning any enrollment receipt. Bound pending
entries. Re-evaluate current grants and catalog containment on every operation.

### Local owner proof and installation identity

Today's listener admits the loopback owner token as a bearer on plain gRPC
(`src/agentd/server.rs:1756–1779`). For the Stage 4 local-owner path, bind a
loopback-only listener and mutually prove possession of the existing owner token
before admitting gRPC. Use fresh client and server nonces and HMAC-SHA-256 with
distinct server and client proof labels. Cover a canonical transcript with the
protocol version, both nonces and the server's TLS certificate digest. The
server sends its proof first. The client checks the proof and uses
the authenticated digest to verify the server certificate for TLS 1.3 on that
same socket. The client sends its proof inside TLS, covering the same transcript
and the TLS exporter channel binding. The agent verifies the client proof,
only then checks its installation binding (so an unauthenticated connection
never reaches the OS credential store), and acknowledges local owner admission
inside TLS with the installation ID. Use a single bounded, expiring
exchange per fresh connection, verify proofs in constant time, and allow no
early data. Send the device bearer and enrollment secrets only after the
acknowledgement. The owner token never goes on the wire in this path. Proof
failure closes the connection without a plaintext fallback. A port squatter
can deny service but learns neither credential. Never forward the owner proof
or token through a proxy or a mirror. [TLS exporter channel binding (RFC 9266)](https://www.rfc-editor.org/rfc/rfc9266.html)

Persist a random installation ID in the agent root and bind it to a non-syncing
OS-protected item outside that root, such as a Keychain item on macOS. Bind the
item to the installation ID and the canonical root's persistent volume UUID and
directory identifiers (inode and birth time, not the device number, which can
change across a reboot or OS update) so a second directory on the same host
also fails verification. Verify the binding before desktop admission and before
advertising the ID as usable. On normal reconnect the client requires the
authenticated Handshake ID to match the proof and its saved installation ID
before offering a device bearer. A first enrollment takes the ID from the
verified local channel. A different ID requires explicit local trust setup.

On a missing item or identity mismatch, treat the root as an unverified copy or
restore. Disable desktop admission until the local owner initializes a fresh
binding. Allocate a fresh installation ID, quarantine copied desktop verifiers
and view records as private recovery data, and require fresh desktop enrollment.
A transient credential-store error leaves desktop admission unavailable pending
retry. A restore with its original verified binding can continue using that ID.
A lost binding can use explicit rebind below. Keep the import and seed
consumption receipts so neither path reimports the legacy stores or reopens a
consumed seed. Neither restoring nor cloning a root invalidates phone pairings.
Keep `phones.json` and its IDs, token digests, grants and revocations under the
existing PhoneRegistry contract, independent of the desktop installation check.

### Rotation, revocation and recovery

- Rotate a desktop bearer with current device proof and a pre-saved replacement
  secret. Atomically replace the verifier and advance its generation while
  keeping the ID and scope. Cancel old-generation view streams. After a lost
  success reply, the new proof can retrieve the matching receipt.
- Desktop device revocation governs only the device's view record. Serialize
  durable revocation with admission, invalidate its generation, cancel its view
  streams and recheck queued view writes before committing or releasing data.
  Clear stale view state and queued patches on device denial. A revoked desktop
  keeps data access through the shared bearer when remote or through the 0600
  owner token when local, under those credentials' existing grants. Prompt the
  owner to rotate the shared bearer when revoking a remote device's view
  enrollment once remote enrollment ships. Require a separate credential action
  to remove independent data access. Surface a failed durable revoke, deny the
  device view in the running service and require a durable retry for restart
  safety. Phone revocation retains its existing behavior.
  (`src/agentd/server.rs:262–269,1764–1769`,
  `crates/gitterm-core/src/remote/phone/phones.rs:493–513`)
- Ship owner-approved rebind in the same release. A local caller proving the
  current owner token can explicitly select a recoverable enrollment during
  re-enrollment after credential loss, such as a Keychain reset or app
  re-signing. List only safe recovery metadata for that owner action and
  validate the selected record against the local principal, client kind and
  verified root or explicitly approved recovery source. This operation grants
  no direct read of the old view to an owner-token-only caller. Require proof
  of the fresh device secret, then atomically retire the old verifier, bind the
  view to the new credential and commit a retryable receipt. Keep the device ID
  when its installation binding survives. On explicitly approved recovery after
  binding loss, move the view to a fresh ID under the new installation and keep
  copied grants disabled. Preserve the view revision, cancel old streams and
  allow only one winner for the recovery record. Open the recovered view only
  with the new verified device proof. A plain enrollment starts with defaults
  once the seed is consumed.

## State keys

A device projection is keyed by installation, authority principal, client
kind and verified device ID, with workspace/tab UIDs for scoped fields. Each
device under the same principal has independent presentation. Shared records
live on their owning agent under installation and resource identity. The
principal and current grants filter shared records and references. The owner
edits settings policy, execution commands and connection definitions.
Credential material and secret-bearing environment values stay in owner-authorized
storage, with redacted projections for other callers.

### Inventory of the three mixed sources

| Source fields | Destination and access |
| --- | --- |
| `settings.json`: `terminal_font_size`, `ui_font_size`, `chat_font_size`, legacy `font_size`, `theme`, `chat_width`, `sidebar_width`, `show_hidden`, `console_height`, `console_expanded` | Device presentation. Use the legacy scalar as a font seed under existing precedence. `show_hidden` is a display preference and confers no listing authority. |
| `settings.json`: `chat.last` (`model`, `effort`) | Device presentation. Remember the last pick across this device's workspaces when shared `remember_last` permits it. |
| `settings.json`: `chat.default_model`, `chat.default_effort`, `chat.remember_last`, `chat.antigravity_model`, `chat.opencode_model` | Shared new-chat defaults and remember policy, edited by the local owner. |
| `settings.json`: `editor`, `agent_presets` (`name`, `command`, `resume_command`, `icon`, `color`), `quick_commands` (`name`, `command`), `task_worktree_root`, `max_concurrent_local_tasks` | Shared, owner-managed execution settings. `editor` is owner-only because custom values are executable argv templates. Preserve profile references and the omitted root-relative default. |
| `settings.json`: `review` (`default_reviewer`, `subagent_model`, `codex_model`, `max_concurrent_reviews`); `policy` (`claude`, `codex`, `antigravity`, each with `coordinator`, `scoped`, `judgment`, `specialist`); `usage.pricing` (model-keyed `input`, `output`, `cache_read`, `cache_write`, `cache_write_1h`, or a null row) | Shared, owner-managed review, routing and pricing settings. Preserve absent role values and unpriced rows. |
| `settings.json`: `notifications.needs_you`, `pr_watch.auto_tell`, `delegations.auto_tell`, `work_notes.auto_commit`, `stt_enabled`, `stt_model_path` | Shared, owner-managed notification, automation and STT policy. Preserve optional STT field presence. |
| `settings.json`: `scrollback_lines`, `terminal_log_mirroring_enabled` | Owner-managed host terminal policy. Retention shapes the shared terminal history resource. Log mirroring opts into collecting full histories for the local HTTP viewer. |
| `workspaces.json`: `active_workspace`; `workspaces[].active_tab`, `workspaces[].collapsed_issue_groups`; `collapsed_repo_groups` | Device presentation. Translate selection indices to imported UIDs. Key Issues collapse by workspace UID and repo-zone collapse by stable machine/connection identity. |
| `workspaces.json`: `workspaces[]` catalog fields `workspace_uid`, `name`, `abbrev`, `dir`, `color`, `location`, `active`, `chats`, `parked` (`note`, `parked_at`), `done_at`, `repos`, `home`, `repos_added`, `repos_removed` | Shared Stage 3 catalog. `color` is shared workspace metadata. `location` preserves the local root or remote host/workspace/root reference. Preserve local mirror rows, order and membership. |
| `workspaces.json`: `workspaces[].run_command`, `env`, `env_overrides`, `guidelines_off`, `claude_in_chrome`, `decisions_repo`; `repos[].dir`, `location`, `run_command`, `env` | Shared repo/workspace configuration with existing layering. Preserve legacy command and env projections and protect sensitive values. `legacy_env_base` is runtime-only and has no source field to migrate. |
| `workspaces.json`: ordered `workspaces[].tabs` (`dir`, `repo_dir`, `startup_command`, `tab_kind`, `agent_config`, `chat_session_id`, `task_id`, `task_session_id`, `worker_shutdown_refused`, `session_uid`); `workspaces[].bottom_terminals` and legacy `repos[].bottom_terminals` (each row's `dir`) | Shared session descriptors and order, reconciled to the Stage 1 registry and Stage 3 catalog. Normalize legacy repo terminals to the workspace inventory. Dock placement and current selection are device presentation. |
| `workspaces.json`: `workspaces[].tabs[].agent_config` (`backend`, `model`, plus `session_path` and `thinking` for Pi, `permission_mode` and `effort` for Claude, or `agent`, `mode` and `effort` for ACP) | Shared session launch configuration. Preserve existing scope and admission checks on attach and resume. |
| `workspaces.json`: `remote_agents` (`id`, `name`, `endpoint`, `auth` token reference, `shell_command`, `session_commands`); `remote_sessions` and `workspaces[].remote_session` (`label`, `host_name`, `ssh_target`, `identity_file`, `tmux_path`, `session_name`, `remote_dir`, `shell_command`, `codex_command`, `claude_command`) | Owner-managed connection definitions and references. Keep credential references private and use redacted connection snapshots. |
| GPUI layout JSON: `version`; `center`, `left_dock`, `right_dock`, `bottom_dock` including each dock's `panel`, `placement`, `size`, `open` and each panel's `panel_name`, `children`, `info` (`stack.sizes`, `stack.axis`, `tabs.active_index`, or `panel` payload) | Device presentation. Validate source `version` as schema metadata. Translate recognized pane/session payloads and tab selection to stable references. Preserve unresolved or unrecognized payloads in restricted recovery. |
| GPUI layout JSON: `regions.fonts` (`ui`, `terminal`), `chat_font_size`, `chat_width`, `sidebar_width`, `sidebar_collapsed`, `sidebar_mode`, `bottom_height`, `bottom_visible`, `bottom_opened` | Device presentation under existing Live/Preview precedence. `regions.session_modes` is runtime-only. |
| GPUI layout JSON: `terminal_sessions` (`id`, `cwd`, `startup_command`, `task_id`, `task_session_id`, `session_uid`, `chat_session_id`) | Reconcile descriptors to the shared inventory. Use the numeric `id` as a source join key to resolve pane references. The derived `bottom` flag comes from device docking and is absent from the source JSON. |
| All three sources: unknown fields, including flattened `extra` maps in the workspace document, workspace, repo, tab and bottom terminal rows | Preserve opaque values with their source object for future migrations and restricted recovery. Exclude them from editable device fields and shared snapshots until classified. |

Sources are `crates/gitterm-core/src/settings.rs:266–402,483–529,549–642,681–713`,
`crates/gitterm-core/src/workspace_config.rs:10–72,144–265,449–511`,
`crates/gitterm-core/src/remote/config.rs:5–39`, `crates/gitterm-core/src/chat/types.rs:496–527`,
`crates/gitterm-core/src/workers.rs:220–229,271–293`, `crates/gitterm-core/src/usage.rs:174–184,298–313`,
`gpui/crates/shell/src/layout.rs:33–49,107–129,223–284,323–339,476–546` and
`gpui/crates/shell/src/theme.rs:9–14`.

Overview focus is currently folder-keyed. Seed its existing durable value in
the device projection. Keep scroll, hover, filters and unsent drafts in memory
by default. If an existing flow requires draft recovery, key by device and tab.
Review viewed marks remain shared among authorized viewers of the same checkout,
file and content identity. Work notes/title data and profiles stay host-owned.
Agent installation/network configuration remains separate.
(`gpui/crates/shell/src/work_background.rs:347–407`,
`crates/gitterm-core/src/review/viewed.rs:20–29,108–120`)

## One handoff and one claim

1. Resolve the legacy desktop and GPUI layout roots from the owning
   installation and the verified Stage 3 activation. Validate source identity
   and isolation, drain Live/Preview and shutdown writers and any external
   Work writer, and hold the store locks or verified writer drain through
   activation. Current Live uses desktop state and the non-sample GPUI layout
   root, and has a shutdown drain. Acquire the legacy source lifetime lock as
   part of the activation fence below before reading the source.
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
   resolves a conflict. The laptop's legacy mirror layouts seed only the
   laptop's agent, under the laptop's mirror/workspace UIDs. Never send that
   seed to the mini or create a mini-side device record for the laptop.
   (`gpui/crates/shell/src/workspace_config.rs:74–93,150–156,1044–1048`,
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
   Revocation, reinstall and rebind leave the seed consumed.

## Storage, wire and rollout

Use the existing separate agent root (`src/bin/gitterm-agent/main.rs:189–201`).
Keep owner-private desktop verifiers and revocation generations separate from
view records and migration receipts. Version the stores, bound receipts,
preserve unknown fields and serialize durable changes atomically off the UI
thread. Secrets and verifiers stay out of snapshots, logs and state exports.

Before adding any fields to `phones.json`, add a defaulted
`#[serde(flatten)]` JSON extras map to both `PhoneRecord` and `PhonesFile`.
Preserve both maps through existing registry writes and the desktop import
without exposing them through public phone responses. Test unknown root and
record keys through a load, mutation and save, including the top-level envelope
rebuilt on write. Require every retained writer to round-trip the maps before
shipping an additive field. Continue to use the
existing registry, token format and ingress. Future explicit phone rotation can
replace the token under the same pairing ID through the existing phone API,
with independent capability advertisement.
(`crates/gitterm-core/src/remote/phone/phones.rs:156–176,625–638`)

Add `installation_id` and capability flags for desktop identity and Stage 4
presentation to the v6 Handshake response
(`proto/gitterm/agent/v6/agent.proto:53–74`). Verify the returned installation
ID against the mutual proof before trusting it on the local path. Specify
additive local desktop enrollment, rotation, owner revoke and owner-approved
re-enrollment with rebind. Provide a self presentation snapshot and revisioned
field patch with request ID. Carry device proof in typed authorization metadata.
For owner-only GUI operations require both device and local owner proof. A
future read-only phone view may save only its own explicitly enabled
presentation fields. Filter workspace and tab references by current grants.
Applying presentation never launches, parks or closes a session.

### Activation fence

Land additive admission before activation. An active-store receipt enables the
fence and makes **Update app** the supported launch and service diagnostic for
an older desktop. Use both existing checks for the two legacy paths.

- Direct desktop writers honor the source `.task-host.lock` before loading or
  writing state. Take that existing lock through final read and activation and
  retain it while serving the activated store. Reacquire it before making the
  store available after restart. This extends the Stage 3 source lock only for
  Stage 4 handoff and fencing. New GPUI uses client-only instance coordination.
  The supported launcher consults the durable receipt even while the service
  is down and reports **Update app** before starting an old runtime. A direct
  legacy binary that bypasses the launcher gets its existing busy-lock error
  while the agent holds the lock. If run while the service is down, its writes
  can reach only historical roots. Activation receipts prevent reimport of
  those writes. (`crates/gitterm-core/src/state_lock.rs:9,142–156`,
  `gpui/crates/shell/src/lifetime.rs:69–81`,
  `gpui/crates/shell/src/startup_failure.rs:12–22`, `src/main.rs:2074–2086`)
- Agent-backed clients already send a protocol version. Raise the local active
  store protocol floor and reject an older Handshake with
  `FailedPrecondition` and **Update app**. The existing server check rejects
  only versions above its maximum. Add the lower bound at activation and
  enforce it on access to activated stores, including RPC calls made without
  Handshake and connections that predate activation. Require the current
  authenticated local protocol for local calls, with no fallback to legacy
  owner bearer admission. Where the legacy listener returns the upgrade error
  to an older client, it returns only that diagnostic. Keep shared-bearer remote
  data routes under their own grants, with no device-view or local-owner access.
  A new client against an old agent shows **Update agent** when it lacks the required
  protocol or capability. (`src/agentd/server.rs:455–465`,
  `crates/gitterm-core/src/remote/client.rs:355–395`,
  `gpui/crates/shell/src/agent_lifecycle.rs:89–103`)

Fence older agents from the active root at installer/service activation and
require a compatible binary for recovery from that root. Recovery uses the
active receipts. Agent outage can retain the last acknowledged projection in
memory as stale. Device auth denial clears it. Save settled patches only, publish
only to the affected device projection, and keep hidden views idle.

## Regression tests required before each change

Run each assertion against the prior implementation and record the failure
before making the corresponding change. Use an authorized positive control for
denials so an absent route or disabled service cannot pass.

1. **Owner-token-only view denial.** Let a local caller with the owner token
   complete Handshake and bootstrap, then deny view reads, patches and streams
   without a verified device bearer. The same owner with an enrolled device
   succeeds on its own record. With two local devices, verify stable IDs across
   restart, lost-response enrollment retry, and rejection of a bare ID, wrong
   host or kind, shared bearer, MCP credential and cross-device selector.
   Exercise existing remote and phone scopes through loopback and deny
   owner-only settings and connections on those routes.
2. **Local peer and copied root.** A loopback squatter sees neither the owner
   token nor the device bearer. Test substituted peer certificates, replay and
   a relay that terminates TLS, with the real agent as the positive control.
   Copy the root without its OS binding and assert desktop admission fails
   for the copied identity. After explicit setup the copy has a new Handshake
   ID, denies the old device proof and cannot repeat a consumed seed. Cover
   both a different host and a second root on the same host. Assert an
   already-paired phone works against the copied registry under the same ID,
   token and scopes, and its existing revocation behavior still holds. Restore
   into the original verified binding and check that the identity survives.
3. **Rotation, revocation and rebind.** Rotate with a lost reply. Verify the
   old view credential and stream terminate, the new credential reaches the
   same ID, no queued view write or response passes committed device revoke,
   and restart preserves denial. The separate owner/shared data grants still
   work. Inject revocation storage failure and surface it until durable retry.
   After losing the local credential, test owner-approved rebind with a fresh
   credential, concurrent attempts and lost replies. Verify recovery preserves
   the prior edits, denies the old device credential and does not claim the
   seed a second time. Cover both app re-signing and loss of the installation's
   OS binding. A plain re-enrollment gets independent defaults.
4. **Laptop mirror seed.** Import a laptop fixture containing a mirror layout
   with a conflicting legacy layout on the mini. The seeded laptop view opens
   using the laptop mirror UID and retains its geometry and selection. Assert
   zero seed transfers or desktop view records for the laptop on the mini.
   Also cover Live/Preview split, scalar/split fonts, aliases, ambiguous keys
   and opaque data. Interrupt before activation and after claim commit, race
   two local claimants and attempt phone and shared-bearer claims. Assert one
   winner, no second import of the Stage 3 catalog or phone store, and no
   extra session launch.
5. **Old client after activation.** Run the previous GPUI binary or its actual
   startup and transport against isolated roots before and after activation.
   Assert the source lock stops its direct writer before opening writable
   state. Verify supported launches after activation show **Update app**,
   including while the agent is down. On the agent path assert a legacy
   Handshake fails and a direct or already-connected legacy RPC cannot mutate
   an activated store. A compatible client must connect and mutate its own
   view. Verify service restart, old-agent downgrade refusal, preservation of
   active records after any direct historical-root writes, and **Update agent**
   for a new client against an old agent.
6. **Scale and isolation.** Verify independent concurrent view patches and
   idempotent receipt replay across reconnect. At 70 panes and 10,000 chat
   events, assert zero presentation writes from chat events or resize frames
   and one scoped publication for a settled patch. Per chat event the view
   store does no work. A settled patch touches one device's changed fields and
   only affected visible UI. Run the standing 71-pane idle budget if update
   wiring changes.

## Owner decisions before implementation

2. **When should seed claim be automatic?** Claim for the first verified Live
   GPUI device when Stage 3 identifies one source set. Require an owner
   choice for ambiguous source roots and leave ambiguous entries recoverable.
3. **Should re-enrollment recover the old view?** Offer the explicit owner-approved
   rebind in the first release. Confirm when the UI should offer it and which
   archived records are eligible. Keep fresh enrollment available and preserve
   revoked records under the agent's restricted recovery policy.
4. **When should phone presentation and administration change?** Ship desktop
   presentation first. Keep existing phone pairing and scopes, and resolve any
   change to remote phone administration in the phone-policy cutover. When a
   phone view is needed, reuse its pairing ID and grant its own presentation
   fields.
