# TRU-150 · Stage 3 workspace catalog implementation

The source of record is Stage 3 of the master plan at `dcf7b315`. Use the
Stage A workspace UIDs, keep closed and parked rows, and expose all local
workspaces to paired phones under their existing scopes. Remote-agent rows
belong in the remote host's catalog, with device-local view entries keyed by
host and workspace UID. Follow the Iced lifetime-lock check for legacy
provider-session adoption and retain history while continuation is blocked.

## A. Catalog and writer

- Put persistence, filesystem preparation and the writer in
  `src/agentd/workspace_catalog/`. Put only the RPC types and client in
  `gitterm-core` beside the workspace DTO and agent client. Never add an
  agent writer dependency to GPUI or mobile.
- Store `workspace-catalog.json` in the canonical agent root. Start with a
  version, immutable catalog ID, monotonic revision, activation receipt,
  ordered `WorkspacesFile` document and an intent receipt map. Persist the
  activation and seed document in the same atomic replacement. Keep
  top-level fields, presentation selections, opaque properties, connections,
  tab/session IDs and tombstones. Assign absent workspace UIDs and catalog
  tab IDs on import without rewriting the source. Plain terminals and bottom
  shells need only a catalog tab ID. Preserve duplicate preassigned UIDs and
  reject ambiguous lookup until repaired explicitly. Checkout equality
  never merges identities. Keep row and tab metadata separate from runtime
  presentation handles.
- Use one bounded queue and a dedicated blocking writer. Wait up to the
  existing two-second document lock budget. Hold no chat or task registry
  lock while waiting, parsing, serializing or persisting. Revalidate identity
  and expected revision, then replace the document using a synced sibling
  temp file and sync the parent directory. Report a write with uncertain
  durability using the same intent ID. Do not overwrite corrupt input.
- Batch consecutive replaceable tab field patches by row and stable tab ID.
  Durable create, move, close and settings intents delimit batches. Order
  every receipt, preserve each committed intent, and emit one committed delta
  per changed transaction. A delta addresses affected rows by workspace UID
  and includes order changes and removals when needed. No-op patches publish nothing. Subscribers recover an explicit
  revision gap with a fresh snapshot. Never poll or parse a store per chat
  event.
- Startup ingest is linear in saved rows, repos and tab metadata. A mutation
  batch parses and serializes at most one document on the writer. In steady
  state, at 70 panes and 10,000 chat events, unchanged metadata should enqueue
  zero writes and trigger zero catalog redraws. A changed patch touches its
  rows and only their interested visible projections.

## B. Drain, import and activate

- Put the cutover in `src/agentd/workspace_catalog/import.rs` and adapt
  `src/iced_retirement.rs` for a catalog caller. Keep the retirement gate,
  source-root checks, Iced/helper drain, and source `.task-host.lock` then
  `.workspaces.lock` held through activation. Retain the gate lock until
  release. `.agent-tasks.lock` is not part of the catalog lease. A current agent
  may exclude a legacy task-worker record only when its task host proves
  ownership of that exact task session and process identity. Keep the
  remaining worker checks.
- Require normal quit and flush from prior GPUI before import. The installer
  requests normal Quit before bundle replacement. An Iced failed-flush receipt
  or a GPUI shutdown marker blocks activation unless the local owner explicitly
  accepts the last saved state. Process identity, worker, source lease
  and verified backup checks still apply. A GPUI acknowledgement requires the
  source lifetime lock and proof that the recorded process is gone.
- Resolve and verify source and agent root identities, refuse overlap,
  symlinks and aliases between the source and destination files, and read the
  legacy document under the source locks. The local client supplies its
  canonical source root and the host verifies the match. A missing workspace
  document is eligible for empty activation only if no historical state
  remains. Existing activation for the same canonical root returns its receipt
  without consulting the historical filesystem. Refuse another source or
  malformed/unsupported destination.
- Read the existing Live activation record using the format in GPUI
  `live.rs`. Reuse its backup only after core `backup::verify` for the
  same canonical source. Otherwise create and verify a backup outside both
  roots. **coordinator 12-16** amended the browser release requirement. Reuse
  a verified backup even while Chrome holds the profile. For a new backup,
  include the profile only if release is verified. Otherwise use the existing
  backup manifest rule to skip it and record that ownership has not been
  released. The migration leaves Chrome open and the source profile untouched.
  Keep existing backup and record untouched. Bind the verified backup
  path and source identity to the agent activation receipt. Record the intended
  backup path before creating it so an interrupted import can resume or clean
  up its partial output. Keep the exact source bytes beside the catalog, in
  mode 0600, with source size, mtime and SHA-256 in the activation receipt.
  If backup creation/verification, import parsing or commit fails, publish
  nothing. Retry an interrupted import by receipt. A catalog is visible only after
  durable activation. Release source locks immediately after this step.
- Keep historical paths for Iced and old GPUI. Installation and discovery
  never repoint those clients to the agent root. A current GPUI uses
  installation-scoped presentation single-instance coordination without
  taking either source store lock. Remove its backup and activation writes.

On a headless host, the local owner can run `gitterm-v6-agent catalog-activate`
after installing the agent. Repeat it to retrieve the existing receipt.
To reset and re-import a verified historical source, run the same command
with `--replace-catalog CURRENT_CATALOG_ID`. The agent retains the previous
catalog and completes the source lease and backup checks before replacement.
The separate `--accept-last-saved-iced` and `--accept-last-saved-gpui` options
record the operator's choice to use the last committed disk state.

On the destination host, `gitterm-v6-agent catalog-import-legacy WORKSPACE_UID FILE`
imports the staged settings, tabs and bottom terminals into that host's
workspace. The JSON object carries an `import_id` UUID and optional
`settings`, `tabs` and `bottom_terminals`. Keep the same import ID on retry.
Directory containment is checked on the destination Mac so host aliases are
resolved there.

## C. Admission, operations and receipts

- Register catalog RPCs with three principals. The loopback owner can
  activate, reset and re-import, accept a failed flush, import legacy host
  tabs, manage permission policy and access the full catalog. The desktop
  shared bearer can create, rename, close, reorder and change colour,
  abbreviation and run command. Paired phones can read the projection.
  Desktop shared-bearer and phone projections carry workspace UID, name,
  directory, repos, colour and state. The existing bearer access to file and
  runtime RPCs continues under the host OS account.
  A run-command edit updates its shared home repository and the affected
  workspace rows in one transaction. Only the loopback owner receives the
  repository settings delta.
- Advertise the versioned catalog capability. Activation requires an explicit
  local-owner request after the new GPUI's first handshake or from the installer
  on headless hosts. Until activation, workspace-bound operations return a
  typed catalog-not-activated error. After activation, workspace-bound calls
  from clients missing the capability return “Update GitTerm.” Check the
  historical source stat at agent start and handshake and surface divergence.
  The GPUI warns if the historical source lifetime lock is held.
- In `src/agentd/server.rs` and `local_host.rs`, take a short-lived copy
  of required registry identities and delegate into the catalog service.
  Resolve chat, terminal and task intents by host/workspace UID and admitted
  checkout. Verify canonical paths and repo membership server-side.
  Shared desktop principals admit a root by explicitly creating a workspace.
  Resolve legacy names only when unique. Phones can start a granted session in
  a parked or closed workspace without changing its state. Workspace deletion
  closes the row and preserves chats. Persist the Keep Running choice so the
  agent can return a workspace when one of its retained sessions asks for
  attention, finishes or fails. A wake changes catalog state without launching
  a session. Starting a phone chat in a parked or closed workspace leaves the
  existing park and wake rules intact.
- Give creation an intent ID scoped to its principal and installation.
  Validate the complete intent before preparing the folder. Record the
  receipt with the row and durable initial tab/draft IDs. Retry after a lost
  ack using that intent. Folder preparation is safe to resume and never
  deletes existing folders or contents. Return a recoverable launch error
  with those IDs if the optional Stage 1 session open fails after commit.
  For a remote success followed by a local failure, reconnect to the same
  host and use the same remote receipt. Keep viewer detach distinct from
  close and stop.

## D. Client entry points

The Live startup conversion follows stage 1(b)'s agent-only task mode. On
the pre-1(b) base, GPUI's local task writer and mirror fallback still require
the historical lifetime lease. Stage 1(d) supplies the agent-owned PTY path
for terminal entry points. The catalog can be registered and verified
independently of those startup and runtime changes.

| Entry point | File-level change |
| --- | --- |
| + → Create | Route `workspace_config.rs` draft and preselected/decisions repos to Create, including directory and initial tab intent. Mount only after the receipt. |
| Open workspace, native folder picker, named new workspace, empty startup | Route `workspace_config.rs` and `live.rs` to resolve/open or the idempotent seed. Preserve the initial CLI or terminal through the Stage 1 PTY API. |
| Add repo, discovered joins, repo edits | Route `workspace_settings_sheet.rs` and `workspace_config.rs` to membership, ordering, home/decisions, env and repo defaults operations. Validate the owning host and admitted checkout on the agent. |
| Reopen, startup restore, close, park/unpark/done | Route `park.rs`, `workspace_config.rs` and `sessions.rs` by UID. Apply committed state before mount/close. Move running-park attention and exit events to the agent. Restore named, parked, closed and background rows. |
| Find, recent chats, Work rail, task links, native picker | Route saved and new chat-folder intents through the same open path. Resolve backend/session and checkout first. Use Stage 1 attach/resume for chat and terminal handles. |
| Remote named workspace, remote folder and remote Find | In `remote_workspaces.rs`, resolve on the owning host within its grants. Keep the device view by host ID and host workspace UID. Resolve old name keys exactly and resolve old path keys to the containing host workspace. Surface “needs a workspace on <host>” when no host workspace contains the path. Offline views show cached names and host availability. Flag an agent missing the capability as incompatible. |
| Phone and task/work callers | Replace file admission/listing in `agentd/phone_http.rs`, the core phone host adapter and task admission with the catalog service. Keep existing scopes and expose all local rows, including parked/closed rows. |
| Tab/bottom terminal, moves, registration/adoption/close | Route `sessions.rs`, tab capture and shutdown paths through targeted UID-addressed operations. Stage 1 runtime handles remain the same. Preserve tombstones and suppress metadata events when no saved field changed. |

Keep `data.rs` runtime WorkspaceId bindings by catalog UID across deltas.
An inactive or blocked catalog shows “Moving workspaces” with retry and a
separate acknowledgement for the last saved state. Phones show instructions
to activate on the host. Use `workspace_uid` on the wire and resolve older
iOS names when unique. All local rows are enabled for phone discovery.

Keep each legacy remote-agent connection and convert its rows into device-local
open views. Import the saved settings, tabs and bottom terminals on the
destination host with a local-owner operation. Merge tabs by session UID.
For the mini, use the two cree8 workspaces, A better Alexa and Mini scratch as
destinations. Preserve history from the former whole-disk view.
Retain local pane entities, input and presentation. Remove workspace file
transactions from the live `desktop_store.rs` path and remove client-side
directory/repo preparation and normal, debounced and shutdown captures.
Apply only affected deltas. During outage keep last acknowledged state stale,
retain drafts, disable mutations and retry uncertain operations by intent.

## E. Fence and verification

- Guard the GPUI/mobile dependency and workspace writer call sites. Fail a
  guard check on any production use of the literal historical workspace path
  outside the import and retirement code. Trace
  startup, create, reconnect, parking and quit against isolated fixtures.
  Relaunch old clients on the historical root and prove its writes cannot
  change the active catalog. Verify no new desktop source lock, backup or
  activation writes.
- Add a 43-row fixture covering the real document shape, closed and parked
  rows, duplicate checkout/host names, opaque fields, selections and existing
  session IDs. Exercise a second import as a byte-for-byte no-op, corruption,
  root/file aliases, interrupted activation, existing/new/corrupt backup,
  stuck writers, failed flush, and retry.
- Exercise each entry point and denied principal, same-intent retry, invalid
  checkout, remote partial failure, links after rename/path/park/tab move,
  ordered receipts and one affected-row delta per change. Keep registration
  and attach responsive when the document lock consumes its full wait.
- Use the niced cargo wrapper and one target directory,
  `/private/tmp/stage3-target`. Run root tests, the GPUI shell suite,
  formatting for both workspaces, and Clippy with and without Excalidraw.
  Record any sandbox baseline failures separately. The task owner has
  explicitly suppressed plan and diff review requests for the R2/R3/R4 work.
