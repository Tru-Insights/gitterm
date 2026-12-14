# TRU-150 · Stage 3 workspace catalog implementation

The source of record is Stage 3 of the master plan at `dcf7b315`. Use the
Stage A workspace UIDs, keep closed and parked rows, and expose all local
workspaces to paired phones under their existing scopes. Host mirrors belong
to the originating host. Follow the Iced lifetime-lock check for legacy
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
  top-level fields, presentation selections, opaque properties, remote
  references, tab/session IDs and tombstones. Assign absent UIDs on import
  without rewriting the source. Preserve duplicate preassigned UIDs and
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
  per changed transaction. A delta carries affected rows and order changes
  only. No-op patches publish nothing. Subscribers recover an explicit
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
  release. The task host keeps its own `.agent-tasks.lock`. A current agent
  may exclude a legacy task-worker record only when its task host proves
  ownership of that exact task session and process identity. Keep the
  remaining worker and browser profile checks.
- Require normal quit and flush from prior GPUI before import. If the Iced
  shutdown receipt indicates a failed flush, block by default and tell the
  operator how to relaunch the compatible client and retry. Expose a separate
  local-owner acknowledgement for importing the last committed disk state
  after a crash. It applies only to the flush check, after writer exclusion
  and process identity verification.
- Resolve and verify source and agent root identities, refuse overlap,
  symlinks and aliases between the source and destination files, and read the
  legacy document under the source locks. Existing catalog activation for the
  same source returns its receipt without reading or rewriting the old file.
  Refuse a different source or malformed/unsupported destination.
- Read the existing Live activation record using the format in GPUI
  `live.rs`. Reuse its backup only after core `backup::verify` for the
  same canonical source. Otherwise create and verify a backup outside both
  roots. Keep existing backup and record untouched. Bind the verified backup
  path and source identity to the agent activation receipt. If backup
  creation/verification, import parsing or commit fails, publish nothing.
  Retry an interrupted import by receipt. A catalog is visible only after
  durable activation. Release source locks immediately after this step.
- Keep historical paths for Iced and old GPUI. Installation and discovery
  never repoint those clients to the agent root. A current GPUI uses
  installation-scoped presentation single-instance coordination without
  taking either source store lock. Remove its backup and activation writes.

## C. Admission, operations and receipts

- Production registration requires a local-owner credential isolated from
  shared-bearer file and terminal access. The starting base exposes
  `ReadFile` and `StartSession` to the existing shared bearer.
  Keep the catalog service available to isolated fixtures until the host can
  enforce this principal boundary without removing supported remote actions.
- Add the versioned catalog capability and snapshot/delta/mutation
  endpoints to `proto/` and the core client. Bind handshake and receipts
  to the installation and owning host. Use the proven local-owner credential
  for administration, never the LAN shared bearer or a phone scope.
- In `src/agentd/server.rs` and `local_host.rs`, take a short-lived copy
  of required registry identities and delegate into the catalog service.
  Resolve chat, terminal and task intents by host/workspace UID and admitted
  checkout. Verify canonical paths and repo membership server-side.
  Discovered paths are candidates, and a remote bearer cannot admit a new
  root. Use exact-unique legacy resolution for existing links.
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

| Entry point | File-level change |
| --- | --- |
| + → Create | Route `workspace_config.rs` draft and preselected/decisions repos to Create, including directory and initial tab intent. Mount only after the receipt. |
| Open workspace, native folder picker, named new workspace, empty startup | Route `workspace_config.rs` and `live.rs` to resolve/open or the idempotent seed. Preserve the initial CLI or terminal through the Stage 1 PTY API. |
| Add repo, discovered joins, repo edits | Route `workspace_settings_sheet.rs` and `workspace_config.rs` to membership, ordering, home/decisions, env and repo defaults operations. Validate the owning host and admitted checkout on the agent. |
| Reopen, startup restore, close, park/unpark/done | Route `park.rs`, `workspace_config.rs` and `sessions.rs` by UID. Apply committed state before mount/close. Move persisted wake rules and scheduling to the agent. Restore named, parked, closed and background rows. |
| Find, recent chats, Work rail, task links, native picker | Route saved and new chat-folder intents through the same open path. Resolve backend/session and checkout first. Use Stage 1 attach/resume for chat and terminal handles. |
| Remote named workspace, remote folder and remote Find | In `remote_workspaces.rs`, resolve on the owning host within its grants. Save the local mirror by host ID and host workspace UID or admitted host-qualified folder. Flag an agent missing the capability as incompatible. |
| Phone and task/work callers | Replace file admission/listing in `agentd/phone_http.rs`, the core phone host adapter and task admission with the catalog service. Keep existing scopes and expose all local rows, including parked/closed rows. |
| Tab/bottom terminal, moves, registration/adoption/close | Route `sessions.rs`, tab capture and shutdown paths through targeted UID-addressed operations. Stage 1 runtime handles remain the same. Preserve tombstones and suppress metadata events when no saved field changed. |

Keep `data.rs` runtime WorkspaceId bindings by catalog UID across deltas.
Retain local pane entities, input and presentation. Remove workspace file
transactions from the live `desktop_store.rs` path and remove client-side
directory/repo preparation and normal, debounced and shutdown captures.
Apply only affected deltas. During outage keep last acknowledged state stale,
retain drafts, disable mutations and retry uncertain operations by intent.

## E. Fence and verification

- Guard the GPUI/mobile dependency and workspace writer call sites. Trace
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
