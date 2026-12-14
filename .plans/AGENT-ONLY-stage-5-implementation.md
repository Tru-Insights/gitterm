# Stage 5 · Durable attempt, worker and delegation recovery

**TRU-150 · Implementation plan**

Stage 5 depends on the completed Stage 1(b) task cutover, including its round 4
fixes. The reference implementation is `be7ea956` and the specification is the
Stage 5 section of `6bfe7765:.plans/AGENT-ONLY-master-plan.md`, with its principal
model, store handoff and completion gates. Stage 5 can ship before Iced retirement
and the catalog cutover. Stage 6 can consume the durable worker outcomes and
Stage 8 can use the supervisor handoff during updates.

Tracey's rule applies to every entry point. The owning agent launches, supervises,
writes, recovers and delivers. GPUI and phone clients display host state and send
authorized requests. There is one service route in preview, normal operation,
reconnect and outage. Closing a UI detaches its view. An unavailable host pauses
commands until it can be reached or started through the existing service start
path. Use the current per-host grants and keep the historical Iced store behind
the 1(b) fence.

The acceptance case is the December 9–12 stale-running failure. A dead worker
left a delegation open, the checkout refused new work, and the lost worker was
the only caller that could send its final report. Recovery must resolve proven
dead workers and release their checkout with the original diff and history
intact. The age of those rows helps find a fixture. Proof comes from the owning
host and the recorded launch.

## Starting point and changes by file

| Area | Reuse and change |
| --- | --- |
| `src/agentd/task_store_handoff.rs` | Keep the source fence, active import receipt, destination lease, archive and round 4 backup namespace. Add the versioned in-place upgrade under the same lease. Keep the source live-launch check and desktop lifetime-lock commit protocol on the first 1(b) import. Restrict the full-byte startup backup to upgrade and recovery operations that need it. Harden explicit root recovery for the new checkpoint and journal together. |
| `src/agentd/task_host.rs`, `server.rs` | Replace the destination `refuse_live_launches` sweep and generic restart reducer with one off-thread recovery pass over active attempts and legacy candidates. The 1(b) reducer fences uncertain delegates but also marks active local task attempts interrupted before any reattachment. Publish task readiness after durable reconciliation, stream rebinding and queue restoration. Keep round 4 ownership retry behavior. |
| `src/agentd/worker_terminals.rs`, `sessions.rs`, `src/bin/gitterm-agent/main.rs` | Move the worker-only PTY owner, bounded screen replay, exit observation, signal and reap code into a private, versioned supervisor mode of the agent executable. Turn `AgentWorkerTerminals` into the service-side registry and attach adapter for that mode. Keep the existing attach bridge and PTY behavior. The worker's stable attach ID survives a new `SessionManager`; its runtime handles are rebuilt. |
| `crates/gitterm-core/src/worker_process.rs` and `worker_process/macos.rs` | Reuse `LaunchIdentity`, platform birth capture, process-group ownership and round 4 handling of positively identified other-user PIDs. Separate recovery observations from authority to signal. Reuse the worker's owned-child, unreaped-leader guard for group signals. Implement and verify equivalent containment on each shipped worker platform before enabling its new launches. |
| `crates/gitterm-core/src/tasks/{model,store,mutation,handoff}.rs` | Extend existing attempts, sessions, delegation results and outbox. Add the common durable transaction for lifecycle edges, admission receipts and checkpoint replay. Replace delegation-only finality and checkout admission checks with generation-bound report and ownership facts. Preserve validation and unknown data for all records touched by the upgrade. |
| `src/agentd/task_executor.rs`, `crates/gitterm-core/src/task_host/exec/{launch,delegate,runs,workers_state,watchdogs,effects,delivery}.rs` | Change existing launch tickets into durable intents, wire PTY launch/resume and Codex review/consult to the supervisor, restore both queues, and reduce exit, handoff and deadlines through the task transaction. Keep provider capacity, queue order, plan limits, watchdog policy, runner validation and delivery reservation. Give `crates/gitterm-core/src/codex_runner.rs` a supervised process transport so its current parsing and result rules can run with `serve` down. |
| `src/agentd/task_panel.rs` | Use the same checkout reservation for queue cancel, stop, archive and background worktree cleanup. Preserve the round 4 queued-delegation cancellation and asynchronous cleanup and publish drain. A pending cleanup and a new launch cannot both reserve the checkout. Reuse the round 4 server-side resume conversation facts. |
| `crates/gitterm-core/src/task_mcp.rs`, `proto/gitterm/agent/v6/agent.proto`, `src/agentd/{server,task_host,worker_summaries}.rs` | Add attempt-bound request receipts and a versioned task projection to the existing authenticated ingress. Publish snapshot-on-subscribe followed by scoped changes. Feed remote worker summaries from the current authoritative task projection with existing workspace filtering and redaction, including during checkpoint lag. Leave PR watch ownership for Stage 6. |
| `gpui/crates/shell/src/task_host_{agent,mirror,panel}.rs`, `gpui/crates/chat/src/delegation.rs`, `crates/gitterm-core/src/chat/transcript_model/delegation.rs` | Replace the task side of the revision-triggered full file reload with service deltas. Drive worker controls, parent cards and the delegation list from the same outcome and attachment facts. Compatible phone and remote reads use the same redacted statuses; current scopes govern which actions are available. Extend `scripts/check-agent-only-host-apis.sh` and `gpui/examples/agent_host_boundary.rs` to reject direct launch, signal, reconcile, queue promotion and writable recovery APIs from the shipped GPUI feature set. |

## Durable records and transaction

The agent-root `tasks.json` remains the task document and checkpoint. The
existing TaskStore is the logical owner of the checkpoint and its versioned
transaction journal. A supervisor can write only its own launch and exit
receipts in an agent-owned private spool. It has no TaskStore lease or mutation
API. It retains evidence until the task owner acknowledges a durable commit.

| Record | Durable fields and meaning |
| --- | --- |
| Task execution attempt | Extend `TaskExecutionAttempt` with task ID, task session ID where applicable, optional delegation ID, opaque attempt ID, launch generation, executor installation/host ID, canonical checkout grant and reservation, request receipt reference, runner kind, harness selection, queue order and intent time. Persist phase, start time, absolute deadline, stop intent, end time, reason and disposition ID. Use an attempt linked to the delegation for a standalone review/consult, which may have no task or PTY session. |
| Task worker/session | Keep `TaskSessionRecord` IDs, harness, conversation and objective-delivery state. Attach execution facts to its current attempt and retain prior links in attempt history. Persist supervisor endpoint reference and identity, worker process identity, stable attach ID, last applied event position, physical execution state and final report reference. A review/consult uses the same execution facts with a pipe/result stream in place of the PTY. |
| Process identity | Existing `LaunchIdentity { pid, birth }` for both supervisor and worker, qualified by host installation ID, platform and boot identity where the platform birth marker is boot-relative. Add group/session identity on Unix or equivalent job identity and a supervisor instance ID. Bind the private handshake to the attempt ID, launch generation, supervisor identity and protocol version. Group membership is evidence for exclusion. Signal authority comes from the verified supervisor's owned child or a kernel-held containment handle. |
| Delegation | Keep `delegation_id`, parent session UID and provider conversation/routing facts, child reference, `previous`/`superseded_by`, result and delivery history. Link the active attempt and generation, record resolution reason, and reference the final report, result and disposition IDs. Keep the worker-recovery flag/reason while its checkout is fenced. Retain requested time-limit options and the effective deadline. |
| Report, exit and disposition | A report carries attempt/generation, report ID, authenticated source, status (`progress`, `done`, `blocked`), timestamp and the existing handoff body. An exit receipt carries the attempt/generation, supervisor and process identities, exit ID, exit code/signal/unknown, observed time, reaped/containment proof and result reference if available. Persist these separately from the disposition, which binds the evidence to the task and delegation outcome and the stable result ID. |
| Admission and delivery receipts | Persist normalized request fingerprint, accepted generation, response IDs/status and the authenticated caller/routing scope. Bind the existing `AgentDelivery` outbox UUID and exact prompt to the immutable disposition IDs and recipient. Preserve terminal delivery acknowledgements and all migrated delivery IDs. |

Keep the existing coarse lifecycle values. Represent `intent`, `gated`,
`attached`, `stopping`, `exit observed`, `recovery required` and
`remote unverified` in the execution facts. An accepted final report is a
durable work outcome. It may coexist with a process that still holds the
checkout. A task can have sibling sessions. Change only the matching attempt
and session and recompute the task's compatibility status from its current
attempt references. Reporting from a detached `task_launch_session` session
therefore works even with no delegation. A verified exit can release a worker
with or without a report.

Use one serialized writer with the destination lease. Each lifecycle transaction
contains the related attempt, worker/session, task, delegation, reservation,
request receipt and outbox changes as applicable. Write bounded record/field
patches keyed by IDs and guarded by the expected generation. Fsync the journal
record before applying it, acknowledging the request or publishing its revision.
A complete record has a length, checksum and monotonic sequence; an incomplete
tail is recoverable, while a corrupt committed record makes task writes
unavailable. On an ambiguous write, hold the reservation, reopen and replay
before returning a result or advancing the queue. Duplicate transitions are
no-ops that return the original receipt and timestamp.

Checkpoint off-thread under the same persistence owner. Seal through a
committed sequence and build from the previous checkpoint and sealed journal
prefix, without cloning the live store under the executor lock. Write and
fsync a replacement snapshot that names that sequence,
rename and sync the directory before rotating sealed journal segments at or
below that sequence. Writes after the checkpoint sequence remain replayable.
Bound the journal by bytes and age with one checkpoint job in flight and
backpressure if storage cannot catch up. Other task mutations use the same
serialization and sequence, including existing full-document commands.
They cannot overwrite a journaled change from a stale snapshot. Ordinary
lifecycle transitions, including a report, exit and delivery acknowledgement,
do not use `commit_candidate`'s full clone/serialize path. Agent readers
consume committed state through the store so they see the same revision during
checkpoint lag.

## Admission, supervisor and recovery

1. **Reserve before launch.** Resolve the host, caller and checkout with the
   existing 1(b) task/preview checks. Persist the intent and its queue ticket
   before replying or spawning anything. The checkout key is the owning
   installation and server-validated worktree identity, backed by the canonical
   path and repository membership. Aliases must resolve to the same reservation.
   Check competing task IDs and all task-executor paths that can write to the
   checkout, including task-linked interactive PTYs. Preserve nonconflicting
   sibling session history and input routing. The single writer takes a
   preparation/execution reservation when promoting a ticket. Recheck
   authorization, plan limits and checkout provenance at promotion and before
   provider release. Use the same checkout check to reserve cleanup before Git
   I/O, then revalidate the exact cleanup reservation at commit.
2. **Gate execution.** The agent starts its private supervisor with the exact
   attempt and generation. Serialize duplicate starts with a per-attempt
   supervisor lock and private directory. The supervisor durably identifies
   itself before creating a provider stub. The stub starts in the owned session
   or job and waits on a private gate before any provider code, prompt or repo
   mutation. It exits on parent gate loss before release. The supervisor receipts
   bind its identity, the owned process and the attach or result endpoint. The
   task owner commits the identity and release authorization before sending
   the generation-bound release. The supervisor records release and consumes
   it once. A crash before gate release leaves either a discoverable gated
   child or proof that provider execution could never start. Ambiguous release
   is reconciled with the existing supervisor or fenced. It never spawns a
   second child for the generation. Seal an abandoned generation under the
   same supervisor lock before releasing its reservation. A helper from a
   delayed spawn must check that state while holding the lock, before creating
   any provider stub.
3. **Run under the supervisor.** It holds the PTY or runner pipes and child/job
   handle across `serve` restarts. It keeps a bounded screen/output replay and
   an event cursor for reattach, with protocol negotiation on upgrade. It
   continues to enforce the admitted absolute deadline with a monotonic timer
   for the live process, including while the daemon is down. A deadline,
   explicit stop or cleanup of a broken attach uses the same guarded
   TERM/grace/KILL, drain and reap path. On Unix serialize group signals with
   reap while the owned leader still reserves the PGID. A birth recheck and a
   naked `killpg` after ownership is lost are insufficient. Keep the checkout
   fenced if descendant cleanup cannot be proved.
4. **Record exit independently.** After containment is drained, the supervisor
   durably writes its exit receipt and any parsed Codex outcome before
   notifying `serve`. A worker's exit code alone cannot certify a successful
   handoff or a review verdict. Use the existing Codex outcome parser and
   distinguish process result from review findings. The supervisor retains
   unacknowledged receipts across loss of the event connection and its own
   normal exit. Worker report RPCs acknowledge only after the service commits
   them. A report that could not reach the service is unaccepted and may retry
   with its original ID while the authenticated generation is still eligible.
5. **Reconcile on startup.** Acquire 1(b) leases and open the active agent store
   on a blocking worker. Replay checkpoint and journal before probing processes.
   Build indexes for queue, checkout, live/pending attempts and undelivered
   outcomes once. Inspect only active, stopped-but-unreaped and explicitly
   recovery-pending generations. Validate the supervisor handshake on the
   owning host, read persisted report/exit evidence, then subscribe from a
   sequence cursor so an exit during rebind is seen as an event or on replay.
   Use the decision table below before starting delivery and promoting either
   queue. Storage failure keeps writes unavailable. An unresolved attempt
   reserves its own checkout and applicable capacity while unrelated work can
   proceed after reconciliation.
6. **Restart and hand off.** For a planned restart close ingress, settle accepted
   writes and bound the 1(b) publish drain. Detach verified compatible
   supervisors with their current evidence and deadlines, or drain through
   the guarded exit path before relinquishing the owner lease. The next
   `serve` takes the lease and binds once per generation; a changed owner
   connection invalidates the prior command channel. Preserve worker identity
   and cursor through a forced daemon kill by keeping the supervisor outside
   the daemon's teardown boundary under agent ownership. A crash marker can
   trigger diagnostics. It provides no liveness or signal authority.

During rebind, restore the worker's authenticated MCP/notify caller registration
before accepting reports, with a stable endpoint across a daemon restart.
Use a per-attempt capability bound to the verified generation, scoped to the
existing worker authority and revoked on relinquishment. Persist only the
verifier with task metadata. A caller ID, task-session ID or the common MCP
bearer alone cannot impersonate a worker generation. Gate new and resumed
objective submission on the same generation. For an objective write with
uncertain PTY acknowledgement, recover via provider conversation evidence or
show the owner that confirmation is needed. Do not auto-paste a possibly
accepted prompt again. Restore watchdog state from task/attempt facts and
bounded supervisor input, avoiding stale turn-end signals or a fresh time limit
after restart.

### Evidence, checkout release and owner view

| Evidence or event | Durable action | What the owner sees |
| --- | --- | --- |
| Queue ticket, no release authorized | Restore FIFO position, time-limit options and provider policy. Recheck authorization on promotion. A cancelled queued ticket and its delegation are cancelled together. | **Queued** or **Cancelled**. Cancel acts on that ticket. |
| Verified live worker with recoverable endpoint | Rebind once, replay from cursor, resume the same deadline and restore its reservation. A verified gated child can resume the pending handshake if grants still permit it. | **Running** or **Waiting for input**, with **Reattach** to the same worker and **Stop**. |
| Accepted `done` or `blocked`, including reports while the worker lives | Keep its final report and result through restart or later exit. Begin or resume orderly close through existing worker-finalization policy. The physical reservation stays until the owner proves the group/job drained; duplicates replay the report receipt. | **Completed** or **Blocked** with the original report card. While draining show **Worker still closing** on the checkout and disable its replacement. A new round can follow once the checkout is released. |
| Receipt from an exit while `serve` was down | Apply report and exit evidence before any live decision. Keep an accepted final report or valid managed-run outcome. On no worker report, record **Interrupted** and an unknown work result, retaining the process exit detail. Apply explicit stop, timeout or runner failure where their receipts establish it. | The original report or review findings, **Interrupted**, **Stopped**, **Time limit reached** or **Failed**, with reason, available output and next action. |
| Identity proven dead and containment gone, with no receipt or accepted finish | In one transaction write one interrupted disposition with unknown result, close that generation's attachment and watchdog, transition the active delegation to `Interrupted`, clear its recovery fence and release its reservation. A valid pre-release abort with proof no provider could execute also releases the reservation with its own interruption reason. | **Interrupted · Worker ended before it reported**. Open the saved checkout or conversation, or use **Send back for another round** or **Re-run**. |
| Live verified child with unusable attach | Ask the owning supervisor to stop and reap via the identity guard. Keep the reservation through the barrier; commit interruption with its reason after proof of drain. | **Stopping for recovery**, then **Interrupted** and retry controls. |
| Missing, ambiguous or unsupported identity; supervisor loss without proof of drain | Persist the reason and preserve the reservation. Without the owned process handle or equivalent containment proof there is no signal or destructive cleanup. A supervisor reconnect, verified host-side drain or earlier durable evidence can resolve the case. | **Recovery required** with the owning host and reason. Retry reconciliation or reconnect. Replacement and worktree cleanup are disabled. |
| Daemon unavailable or remote host partition | Disconnect is a projection. Keep the owning host's last acknowledged data as stale, with a remote-unverified marker. Only the actual owner can decide exit, adopt a supervisor or release the checkout. | **Detached · Agent unavailable** or **Waiting for verification on <host>**. Reconnect or use the allowed service start action. |

For the stale 12-09 through 12-12 case, retrying startup must reproduce the
same interrupted card and release, including when the task still exists.
After committing proof for the old generation, drop its runtime reservation
and promote eligible work. Preserve the directory, branch, changes, reports,
provider history and request attribution. Release affects only that generation
and only that reservation. It does not reopen an archived task or override
another legitimate owner of the same checkout. Stop tracking/dismissal affects
presentation or reporting; it cannot substitute for a stop-and-reap or clear an
unverified checkout. Preserve the existing cancellation policy for queued work.

Give the parent card, inbox and task panel the same result and reason. Use the
existing delivery outbox and agent chat receipt path to emit one disposition
for interruption, stop and timeout as well as successful and blocked outcomes.
Respect current auto-tell, manual send, held/busy and recipient authorization
policy. A closed or unavailable recipient leaves its card and pending delivery
available on reopen. Retrying delivery reserves or reuses the same receipt; it
never creates another attempt. On an indeterminate provider submission, keep
the outbox held until the recipient can establish whether it accepted the ID.
Any remaining historical pane-delivery transport must preserve that rule across
disconnect and may not turn an ambiguous submission into a new send.

### Idempotency and authority

- **Admit, retry, stop, cancel, send back.** The key is owning host, verified
  principal and durable caller scope, operation and request ID. Store a
  fingerprint of the normalized inputs and read the receipt after rechecking
  authority on reconnect. Reject the same key with different inputs. Stop and
  cancel target the exact attempt/generation or queue ticket. A deliberate
  retry uses a new request ID and generation and a linked delegation round when
  there is a parent. Preserve the original report and delivery. A resume may
  reuse the task session and conversation while creating a new attempt.
- **Launch and bind.** Use `(host, attempt_id, generation)` for gate release,
  attach-ID allocation and the supervisor lock. Reconnect uses the same attach
  ID and replays from its cursor. Slot release and the first exit disposition
  are compare-and-set on the same generation. An old helper, callback, stop,
  watchdog or report cannot affect a replacement.
- **Report and exit.** Use `(attempt_id, generation, report_id)` and
  `(attempt_id, generation, exit_id)`; IDs are fixed by their authenticated
  emitter before retry. A report committed before terminal reconciliation keeps
  its meaning. Reconcile consumes accepted evidence and seals the generation
  atomically; late conflicting reports cannot rewrite a disposition. Progress
  cannot finalize a session. The stop and deadline paths use the same reducer
  as exit, preserving an already accepted finish. A valid old report retry can
  only retrieve its receipt.
- **Disposition and delivery.** Allocate one stable disposition/result pair
  per accepted outcome in the transaction. Key outbox membership by disposition
  and authorized recipient. Preserve existing delivery batching by storing its
  exact membership, selection and prompt with the reserved UUID. A retry first
  checks that UUID's recipient receipt and resends only according to the
  existing receipt protocol. Acknowledgement closes the outbox entry in the
  same transaction as the delivered flags.

Use 1(b) membership and canonical containment before task effects until the
catalog supplies those facts. Authentication of a shared bearer, including over
loopback, grants only its existing scoped action. Phones retain paired action
scopes. Local repair and service lifecycle controls require the local-owner
principal. Use private permissions, endpoint peer validation, version and
challenge checks for supervisor IPC. Bind it to the selected agent root and
expected process identities. Reject symlink/reparse escapes, stale owner
connections, recycled process IDs and an endpoint that answers for another
attempt. Keep capabilities, absolute spool paths and process identifiers out
of phone and remote summaries. The supervisor never accepts arbitrary signal
targets or a launch command from a client.

## In-place migration and rollout

1. Use the completed 1(b) import as the sole source of truth. Back up the
   agent-owned file once at upgrade, using the owned rotation namespace, and
   preserve all historical archives and pre-existing backups. Under the
   destination lease validate the existing active-import receipt and task
   document. Atomically activate the new versioned checkpoint with its starting
   sequence and migration receipt. Resume an interrupted upgrade from that
   receipt/checkpoint. Leave a failed upgrade inactive for task commands.
2. Preserve IDs, array/history order, permissions, unknown fields, checkout
   and transcript references, outbox and delivery receipts. Round-trip unknown
   JSON subfields on touched records without rewriting them through a lossy
   typed projection. Preserve completed, blocked, failed, cancelled and
   already-interrupted outcomes and prior handoffs. Retain evidence on
   unresolved sessions even where 1(b) already interrupted their tasks. Give
   inferred links and receipts deterministic migration keys based on the
   original record IDs and exact session associations. Legacy history with
   ambiguous links remains readable and carries its provenance.
3. Match in-flight local rows to their existing attempts, task sessions,
   launch identities and delegation records. Use a durable exit if present.
   Otherwise prove the recorded leader and its possible containment gone on
   the owning host, or acquire an identity-bound drain receipt before marking
   interrupted. A PID birth mismatch or a positively foreign PID excludes
   that process, but full release still requires ruling out surviving original
   members. A legacy live worker without a compatible supervisor stays fenced
   until verified drain. Fence missing identities, unverifiable ownership and
   unresolved legacy worker/checkout associations. Never derive death from
   task existence, age, desktop exit or a remote timeout. Preserve verified
   queued tickets with their original order. Only reconstruct a legacy
   unstarted ticket if the saved intent and its scope can be recovered;
   otherwise expose the unresolved row for explicit retry after a safe release.
4. Write an agent checkpoint schema version an old writable loader will refuse
   before creating any Stage 5 provider. Keep legacy statuses in the service
   read projection, with additive recovery/attachment detail for current
   clients. Match the current GPUI cutover to the versioned stream; older
   clients get a compatible stale/read-only view and **Update GitTerm** when
   a command needs the new contract. Current clients connected to a 1(b) agent
   show **Update agent** for recovery actions. An explicit root recovery must
   move the authoritative checkpoint and journal together after verified
   quiescence. A failed upgrade recovers with a compatible service from the
   same agent root. Installing 1(b) against an active Stage 5 store must fail
   closed, even with live supervisors and a free daemon lease.

## Verification and acceptance

**Platform gate.** Before widening admission, demonstrate the supervisor
handshake, owned child, process birth/boot lookup, attach transport, durable
receipt and teardown on each platform in the shipped worker support set.
Use packaged agent startup and upgrade paths, including macOS service restart
with supervision enabled. Prove that the service manager and installer let a
supervised worker survive a daemon-only restart and that a compatible new
agent can negotiate with an older supervisor. For incompatible helpers drain
or defer upgrade. Verify Unix group ownership with descendants and, if a
Windows worker configuration ships, equivalent creation-time identity, job,
exit and containment guarantees there. An unverified adapter refuses new
worker launches with an actionable error, and treats old records as unknown.
This is a platform support check, independent of any app/agent routing setting.

**Isolated process test.** Add a headless companion to
`examples/worker_delegation_smoke.rs` for the real binary, exercised by the
agent process integration suite.

1. Start an isolated agent with fixture desktop and agent roots, distinct
   endpoints and a disposable repository and worktree. Use a deterministic
   worker fixture with PTY input/output, a child descendant and a wake/exit
   barrier. Launch it through authenticated task ingress and obtain the
   original attempt, generation, checkout reservation, worker PID/birth and
   attach IDs. Close its client connection and verify the worker keeps going.
2. Send SIGKILL to the fixture `serve` PID only, after checking its captured
   identity. Confirm the supervisor and provider keep the same identities.
   Restart `serve` with the same roots. Rebind and exchange terminal input
   and output across the verified attach, confirm its original deadline and
   submit a handoff using the restored caller binding. Resend the launch
   request and contend for the worktree concurrently. Assert one provider
   invocation and one owner, session and delegation. Assert the competing
   launch remains fenced until confirmed drain.
3. Repeat with the worker exiting while `serve` is down, first after a
   committed report and then before any report. Verify the surviving receipt,
   correct outcome and one result ID/card/delivery after repeated restarts.
   Confirm cleanup of the tracked process group and allow a new delegation
   on the same worktree. Check the old diff and task history. Repeat with
   forced time-limit expiry while the daemon is down. Use the normal planned
   restart route as well as SIGKILL. Exercise the review/consult pipe path
   with deterministic runner output and exit, including exit during outage.

**Crash and regression coverage.** Extend `src/agentd/task_owner_tests.rs`,
`task_executor_tests.rs`, core `task_host/exec/{worker_tests,delivery_tests}.rs`,
the stage45 task fixtures, process tests and the GPUI/card fixtures. Inject
failures before and after intent fsync, supervisor spawn, gated child creation,
identity fsync, release acknowledgement, report commit, exit receipt,
multi-record disposition, checkpoint activation/rotation and final delivery
ack. At each boundary restart twice, retry the same command, and assert the
original IDs, no double invocation or signal to a recycled group, no stale
`Running` card and no early checkout reuse. Cover:

- Child exit before the spawn reply, during rebind, with descendants, after a
  deadline, and concurrently with a stop, report, queue cancel or replacement.
  Confirm a verified finish survives all exit orders. Verify a standalone
  reported session, late/conflicting handoff, blocked round and follow-up back
  into the same checkout.
- Missing receipt, lost supervisor, broken live attach, unavailable inspection,
  root/other-user PID, recycled PID/PGID, changed boot, denied IPC, revoked
  caller and ambiguous legacy launch. Test both safe interruption on proof and
  continued fencing without proof. Test a fixture with both dead December-era
  running rows and valid live/queued rows.
- Same worktree under aliases or multiple task IDs, symlink/path substitution,
  stale generation input and stops, worktree cleanup contention, and admission
  on local owner, remote bearer over loopback and remote transport, and paired
  phone credentials. Test stale projection during a network partition with no
  local signal, release or retry execution.
- Upgrade and replay with old and current Stage 45 fixture shapes, unknown
  fields, existing pending and acknowledged deliveries, and a corrupt journal
  or failed checkpoint. Test concurrent writes through MCP, task panel and
  headless ingress, 1(b) lease contention and an older writable loader's
  refusal. Run the negative GPUI compile fixture with its positive control and
  a process ownership test showing that closing or reconnecting the app
  creates no worker process. Run the repository's build/test/lint gates for
  implementation under isolated roots.

**Scale and measurement.** Use a generated or sanitized fixture matching the
hundreds of tasks and 23.7 MB task document, including long attempt histories
and mixed local and remote records. Add 70 panes and a 10,000-event chat, one
slow task-stream consumer, and both a small live set and a saturated queue.
Capture startup parse, replay and probe time, peak memory, bytes and fsyncs
per lifecycle transition, checkpoint time, watchdog wakeups, publish count
and rendered-view counts. Compare against 1(b) on the same fixture.

| Path | Cost and acceptance gate |
| --- | --- |
| Cold start | One off-thread decode and validation of the 23.7 MB checkpoint, one index build and one bounded journal replay. Process inspection and handshakes scale with in-flight identities and unresolved legacy candidates, with bounded parallelism. Report migration backup and checkpoint costs separately from a normal restart. |
| Idle and watchdogs | Wait for worker events and the next due deadline or bounded active-worker probe. Zero whole-store reads, serializations, task broadcasts or per-pane wakeups from Stage 5 while idle, even with suspended feeds. Keep deadline work proportional to due entries and active attempts; stop wakes when the active set empties. Use `idle_redraw_tests::big_workspace_attention_pulse_budget` for the standing 71-pane, ten-second budget. |
| Single exit/report | Targeted lookup and mutation of related rows, one bounded journal transaction per accepted edge and one matching outcome publication. Zero full-file clones, reads or checkpoint writes on the synchronous path. Serializing all 23.7 MB for each of intent, identity, release, report, exit and delivery-ack would write about 142 MB per ordinary round before outbox reservation or retry. This is why the checkpoint runs off the event path. |
| Fan-out at 70 panes | Send the task/worker delta and parent disposition only to matching subscriptions. Render the affected visible worker view, parent card or task/delegation row when its output changes. A hidden view has no render work and resolves current state on show. No chat transcript read or iteration over 70 panes for one worker change, and no work proportional to the 10,000-event chat. A subscriber that falls behind gets a fresh scoped snapshot at its next subscription, without blocking the task writer. |

## Implementation slices in order

1. **Verify dependencies and adapters.** Confirm the 1(b) round 4 merge and
   owner lease/cutover tests. Prove supervised PTY and pipe lifetimes, process
   identity, receipt atomicity and packaged restart on shipped worker
   platforms. Record R2 process/authority, R3 schema and R4 scheduler and
   publication evidence for the coordinator's plan gate before production
   implementation.
2. **Add the task transaction and compatibility fixtures.** Add durable record
   fields, generation and request receipts, scoped indexes, deterministic
   replay and the same-root schema migration. Test checkpoint and corruption
   handling and legacy round trips. Land additive service and storage contracts
   before switching normal production launch or activating the new schema.
3. **Integrate supervised launches and exits.** Wire the existing worker,
   resume, queue and review/consult paths to intent, gate and supervisor
   receipts. Keep the process group/journal protocol private to the agent.
   Restore caller binding, enforce deadlines during outages, and complete
   checkout reservation and cleanup integration. Verify with isolated process
   fixtures before routing production launches through it.
4. **Reconcile outcomes and follow-up.** Replace blanket restart interruption
   and the destination live-launch sweep. Rebind only verified supervisors,
   replay exit/report/outbox events, release proven-dead reservations and
   enforce recovery fences. Finish same-checkout related rounds and manual
   stop/retry with new-generation receipts. Pass kill/restart and crash matrix.
5. **Cut over the clients and enable the schema.** Activate the migrated agent
   store before accepting Stage 5 launches, match the GPUI and service
   capability, wire scoped task updates and cards, and remove superseded
   publication and volatile ownership paths. Require the scale, compatibility,
   process and compile-guard evidence on the cutover diff. Completion means
   the shipped client/agent pair can recover unattended, including the stale
   checkout case, with the sole owner in the agent.
