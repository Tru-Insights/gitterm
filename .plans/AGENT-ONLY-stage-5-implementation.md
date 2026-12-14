# Stage 5 · Worker recovery after agent restart

**TRU-150 · Implementation plan**

Stage 5 round 2 merges Stage 1(b) round 5 (`2e1c894f`). Round 4 rewrote `refuse_live_launches` and the restart reducer. Read
`docs/briefs/1b-round4.md` in the coordination repo and check the merged
contract before changing either path. Keep the source import fence, the
agent's exclusive task-store lease, and round 4's lock retry, queue
cancellation, cleanup and backup rules.

This plan amends master plan lines 380–388
(`6bfe7765:.plans/AGENT-ONLY-master-plan.md`) per
**WORKER-SURVIVES-RESTART** in `docs/agent-only.md`. The agent owns worker
recovery. A restart ends the worker. Without a final report, a proven-dead
worker shows **Interrupted · agent restarted**, releases its checkout and
produces one interrupted notice for its parent. The diff and transcript
remain available. **Resume** is explicit and starts a new attempt in the
same conversation and delegation chain. Closing a client still just detaches
its view.

## In-session guard

Keep the existing PTY attach in `src/agentd/worker_terminals.rs` and
`sessions.rs`. Start a small guard as the worker's session leader. The guard
holds the read end of a private pipe from `serve`. Set close-on-exec as soon
as the pipe is created. Stop, time-limit expiry (WORKER-LIFECYCLE item 3)
and orderly shutdown close the writer. Also check the guard's parent PID
against the original `serve` PID. A concurrent exec can inherit the
writer in the window before macOS applies FD_CLOEXEC. The guard handles HUP,
TERM and INT as shutdown requests and ignores TTOU so PTY foreground
handoff can finish. It sends TERM, polls for provider exit for up to two
seconds, sends KILL to surviving groups in its session, reaps the provider
and verifies the session has drained. Stop, deadline and close-after-report
wait outside the task executor. The stop returns a shutdown refusal if the
guard and PTY cannot finish within eight seconds. The executor services
reports and other task actions during that wait. Orderly `serve` shutdown
interrupts all guards before joining them against one eight-second deadline.
Normal worker exit drains the session and sweeps detached descendants.

Put the provider in its own foreground process group within the guard's
session. Signals to detached workers use individual PIDs with matching birth
times. Before admitting the provider, atomically write a private receipt with
the guard identity and a fresh environment marker. Update the receipt when the
tracked group set changes, pruning groups with no live member and recording a
leader's birth when available. The final write records the exit disposition
and whether the guard could verify drain. Recovery independently checks
surviving groups, the marker and the checkout when the guard is killed before
that write. Consume the receipt after committing the matching exit or recovery.
Startup sweeps files that no unresolved guarded row owns. While the recorded
guard lives, it retains drain authority. After it dies, recovery stops workers
whose attempt marker and birth it verifies, excluding the agent and its
ancestors. Once per attempt per agent start, recovery sends SIGTERM, gives
the marked processes up to two seconds to exit, then sends SIGKILL to
survivors. Each signal re-verifies process birth. Recovery probes again
without signalling. The guard publishes its receipt before starting the
provider. If the receipt is absent, an empty session and cwd check releases
the checkout with the restart notice.

On macOS, a drain or recovery sweep checks same-user processes with
`KERN_PROCARGS2` for the attempt marker. After a lost guard, a failed drain,
or an inspection failure, the checkout sweep uses `PROC_PIDVNODEPATHINFO`
to keep the row fenced when a live process has its working directory in the
checkout. It names the oldest live member of the occupant's process group, so
a rotating child leaves the fence and the task file unchanged. The owner sees
the PID and command with **Release folder**.

Darwin hides the environment marker for every Apple system binary, including
`/bin/bash`, `/bin/sh`, `/bin/dash`, `/bin/sleep`, and Apple binaries in
`/usr/bin`. The argv marker covers only system zsh started through the
worker launcher. After a guard is killed, the cwd fence is the only backstop
for every other detached system-binary writer. The fence names the occupant
and persists until it exits or the owner attests. A writer with its cwd
outside the checkout is invisible to that fence, a known limit shared with
v6. Clearing the environment, overwriting argv, and jobs started through
`launchctl` or `open` can also escape attribution. Shared daemons a worker
starts first, such as a tmux server, an ssh ControlMaster or sccache, inherit
the worker marker and are stopped during drain. [Darwin process-arguments implementation](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_sysctl.c#L1307)

Fold the launch link and guard's native identity (PID and birth, with PID
equal to SID) into the existing launch commit before acknowledging or
admitting a worker report. The guard holds
the provider behind a gate until `serve` sends `go` after that commit,
including on direct launches. A guard without `go` exits without executing
the provider. Verify that the worker inherits neither the lease nor the
pipe writer and that orderly shutdown drains before unlocking. No duplicate
lease descriptor is needed.

## Proof, recovery and owner release

Apply these rules on the owning host before delivery and queue promotion.
Use the latest task, session and delegation associations available after 1(b).

| Evidence | Action |
| --- | --- |
| Matching durable receipt proves drain | Apply it after checking for surviving tracked groups and, during recovery, the marker. Preserve an accepted final report. Otherwise commit the interruption or the known stop or timeout and release the reservation. |
| Recorded leader PID has a different birth time, or is absent and the launch scope is proven empty | For a legacy group use `killpg(pid, 0)`. On `EPERM`, inspect group membership and require no live process owned by the agent's user. Check the recorded SID for surviving session members and use any persisted group and marker data for a guarded launch. Commit **Interrupted** if there is no accepted final report, and release the reservation when the checkout is clear. |
| Live same-birth guard, or absent guard with surviving members | Keep a per-checkout recovery fence. A current guard can finish its drain and supply proof. When drain is uncertain and the guard has died, signal matching birth-checked marked PIDs once per agent start. Each fence retries independently from two seconds to a maximum of sixty seconds. Release folder rechecks its row immediately. The sweep runs outside the executor lock, then revalidates the row before committing. A successful empty marker, group, session and cwd check releases the reservation. |
| Verified unstarted queue ticket | Keep the FIFO position and cancellation rules. |
| A saved launch with unavailable process inspection, a previously active row without a launch identity, or a sessionless row without a verified queued ticket | Keep the affected reservation and show **Recovery required** with the reason and **Release folder**. Import and startup continue for other rows. |
| Host unavailable or ambiguous association | Show the last known outcome as unverified and retain the affected fence until the owning agent has evidence or the row qualifies for owner release. |

Per round 4 item 1, a birth lookup's `EPERM` for a positively identified
foreign-user PID means the PID was reused. The unresolved December-shaped
rows for 1156, 12785, 17107, 19140 and 68605 must reach **Interrupted**.
Zombies and other users' processes do not count as live members of a legacy
worker group. An inspection error leaves that checkout fenced. A guarded launch checks live
session membership after the leader is gone and can therefore settle
while the dead leader is still awaiting reap.
In the 23,767,548-byte rehearsal copy, the exact sessions for 1156, 17107,
19140 and 68605 already have delivered reports. Preserve those reports.
The 68605 task has a separate, later running session, which needs its own
launch proof. Exercise all five PID values with unresolved fixture rows.

When two guarded sessions share a task, settle each session and delegation
separately. The session on the attempt sets both the task and attempt outcome.
A sibling's launch failure updates its own session and delegation only. A
surviving sibling holds the checkout reservation until it drains, at which
point the task settles using the owner's recorded outcome.

Commit the interruption, matching delegation result and existing notice/delivery
identity before releasing the checkout. Repeated startup keeps the same
outcome and parent notice. Respect existing held/auto-tell behavior and
delivery reservations. Keep other attempts and checkout owners intact.
Age, a desktop exit and a remote timeout are diagnostic context only.
After startup, check the fenced rows for late receipts or new zero-signal
proof. Bound the work to those rows, off-thread under the lease, and apply
it before admitting a launch that would reuse the checkout. Retry unresolved
rows at intervals that double from two seconds up to one minute. Check newly
exited guards promptly without resetting the retry interval for older rows.
A late receipt must be enough to release the checkout in the first restarted agent.

**Release folder** implements **RELEASE-UNPROVABLE**. Use the local-owner
`HostAction` boundary in `src/agentd/server.rs` and the task panel. Show the
folder and unresolved reason, and require explicit confirmation that the
owner has verified it is safe to reuse. Under the lease, recheck the target
row, checkout reservation and evidence. Record **owner-attested** with the
actor, time and reason. Close any unresolved matching delegation as
Interrupted and clear only that reservation in the same commit. Preserve
accepted reports, directory, branch, diff, transcript and history. Repeats
after success have no further effect. Reject stale targets, known live
workers, verified queued launches, remote callers and paired phones. The
owner can confirm release while the named non-worker occupant is still live.
Attestation confers no process signal authority.

## Final reports and Resume

Use `TaskStore::commit_candidate` (`crates/gitterm-core/src/tasks/store.rs:1670`)
for the existing launch, report, exit and delivery acknowledgement commits.
Fold identity into the launch commit. Keep existing TaskStore and outbox
semantics.
Commit an authenticated worker's `done` or `blocked` and its session finality
before acknowledging the call, including sessions with no delegation
(WORKER-LIFECYCLE item 1). The current `worker_session_is_final` at
`store.rs:1400` only reads delegation status. Store the finish on the
reporting attempt and update the matching delegation if present. Report
acceptance and physical drain are separate. A final report can arrive while
the worker is still closing, and the checkout stays reserved until drain.
Progress is non-final. Exit, deadline and restart reducers preserve the
accepted report. Duplicate or late reports cannot overwrite the finish or
affect a newer attempt. Reuse the existing delivery receipt for replay.

**Does worker Resume run in the agent?** Yes, for a recorded conversation
supported by the existing route. `src/agentd/task_executor.rs:396` handles
`ResumeTaskWorker` through `resume_worker` in
`crates/gitterm-core/src/task_host/exec/launch.rs:485`. It validates the
worktree and conversation, checks for a missing Claude transcript or a live
duplicate, and spawns through the agent terminal owner. Ordinary Resume uses
the v6 conversation command (`task_host/restore.rs:216`). Interrupted Resume
uses the saved launch command and passes the continuation prompt.
The prior spike exercised chats. Verify this worker path in the restart
test. Wire Interrupted through it with a new attempt and a related delegation
round that keeps the original parent routing. Give the resumed worker a new
task-session caller ID so an old report cannot address it. Preserve the
provider conversation ID, old result and history. Pass the round-4
conversation directory facts and surface missing history explicitly.

**What happens to a report while serve is down?** `LocalHost` starts the MCP
proxy inside `serve` (`src/agentd/local_host.rs:275`). It binds a transient
loopback endpoint and bearer (`src/agentd/mcp_proxy.rs:42`). When `serve` is
down the connection fails. When the proxy is up but lacks an owned task
backend or a registered caller it returns 503. A failed backend request returns
502 (`mcp_proxy.rs:163`, `:269`). The proxy forwards once with no offline
queue or replay. A report that never reached the store is unaccepted. A report
committed before a lost response remains durable, and recovery reads it before
considering interruption. Resume uses the new agent's current endpoint and
caller registration.

## Idempotent migration

1. Under the merged 1(b) lease, open the active agent store on a blocking
   worker. Use one startup pass and one candidate commit if anything changed.
   Keep the source handoff validation on first import. Before the first
   migration write, make one atomic backup of the original in the owned backup
   namespace, with a deterministic name so a crash and retry reuse it. Keep
   pre-existing backups and archives. A write failure holds task readiness.
2. Preserve IDs, order, history and unknown fields, checkout and transcript
   links, accepted reports and delivery receipts. Preserve terminal outcomes.
   Match active or fenced local rows to their exact session and launch
   evidence, including reported sessions still awaiting drain and rows
   whose task 1(b) already marked interrupted.
   A legacy report can have a recorded launch without a drain marker. Probe
   each such linked session once during migration, and keep settled reported
   rows intact when death is proven. Keep remote ownership and restore valid
   queued work in order. Ambiguous legacy links retain provenance and a fence.
3. Apply the death-proof table and persist the minimal recovery facts and
   migration marker in the same atomic commit. Use original row IDs for
   deterministic migration and notice deduplication. With the same evidence,
   a second run performs no write, adds no backup or notice, and leaves IDs,
   timestamps and queue order intact. A later startup may resolve a previously
   fenced row when it has new evidence.

First-start migration and later rechecks run on the blocking pool. The
pre-migration backup includes the source digest. Repeating the same import
keeps one backup, and a different unmarked store gets its own backup.
The stop completion tick examines only outstanding stops, with no pane or
transcript reads at 70 panes or 10,000 events.

## Behaviour changes

- Launcher-started system zsh sees `$0` as `/gitterm-worker/<uuid>/zsh`.
- The worker's `PATH` gains `worker-shell` and the launcher rewrites
  `CLAUDE_CODE_SHELL`.
- Rows with a missing identity can show `CheckoutInUse`.
- After a guard is killed, any same-user process in the checkout keeps the
  folder fenced until the process exits or the owner attests.

## Verification

- **Real-binary hard kill.** In isolated desktop, agent and provider roots
  with distinct listener ports and a disposable repo, launch a fixture worker
  with a live descendant that ignores TERM. SIGKILL only the captured fixture
  `serve` process.
  Verify drain and the atomic receipt. Restart and assert the old group is
  gone, one **Interrupted** result and parent notice, and checkout reuse.
  Resume the same conversation with a new attempt and report `done` to the
  original parent. Restart twice and verify no extra writes, backups, notices
  or delivery IDs. Also kill between spawn and commit, exercise deadline drain,
  close the PTY master, hold a stray copy of the pipe writer open, lose the
  guard receipt to test the zero-signal fallback, and run with a descendant
  in a separate process group in the same session.
- **Report then crash.** Commit `done` and `blocked` before crashing or
  observing exit, including a standalone session and a dropped response.
  Check session finality, preserved report and parent delivery, and no release
  while the worker group is still live. Exercise report ingress while
  `serve` is down and a stale report after explicit Resume.
- **December-shaped migration.** Include the five reused root/other-user
  PIDs, an absent leader with and without an existing group, missing identity,
  a sessionless unqueued row, a verified live row and valid queued work.
  Check one migration commit and backup, preservation of unknown fields and
  prior receipts, and a second startup with no changes. Check local-owner
  Release folder and rejection of a stale action, a live launch and a phone
  action.
- **Lease contention.** Run two isolated agents against the same fixture
  roots. The second `serve` reconciles nothing without the lease.
- **launchd rehearsal.** Use a unique scratch LaunchAgent label and config
  root under `/private/tmp/stage5`, then boot out that label. Measure
  `bootout` and `kickstart -k` with the installed plist's process-group
  defaults. Test late receipt recovery after `kickstart -k` with a
  TERM-ignoring descendant and verify that the first fresh agent releases
  the checkout. Repeat with a real Claude worker on the mini using a
  dedicated test login, disposable roots and unused listener ports.
  Replace the scratch plist as the install rehearsal. Verify transcript,
  diff, one notice, explicit Resume and the resumed report's parent route.
- **Cost.** On the 23.7 MB fixture, compare baseline and Stage 5 startup
  parse, scan, probe, backup and commit time, peak memory, and bytes/fsyncs and
  duration for each existing commit edge. Keep full-file I/O on the agent's
  background path and process probes proportional to active/fenced rows.
  On macOS, 32 samples over 1,204 processes averaged 4.17 ms for the periodic
  guard scan, 55.11 ms for a drain scan that checked every same-user process
  for the marker, and 10.62 ms for the checkout sweep. The periodic scan runs
  in the guard once per second per live worker, with writes only when tracking
  changes. The marker sweep runs during drain and recovery. The cwd sweep
  runs during uncertain recovery and owner confirmation, outside the UI.
  The round 7 native scan at 1,219 processes averaged 28.4 ms with the
  marker and 8.6 ms for the cwd sweep. A recheck with the same occupant
  leaves the task store revision and its view notifications unchanged.
  Recovery selects only rows whose deadlines are due. Each sweep runs on
  the blocking pool while the executor continues handling other task events.
  At 70 panes and a 10,000-event chat, recovery adds no per-event transcript
  scan, all-pane notify or hidden-view work. Check the affected task row,
  worker view and parent card, and the standing
  `idle_redraw_tests::big_workspace_attention_pulse_budget`. Run repository
  build, test, lint and format checks for implementation.

## Implementation slices in order

1. **Verify dependencies and process behavior.** Start at the merged 1(b)
   round-4 head. Confirm lease and reducer behavior, PTY containment, EOF,
   group drain and receipt atomicity. Measure launchd `bootout` and
   `kickstart -k` against the guard and the return from `killpg(pgid, 0)`
   while the group leader is a zombie. If launchd kills the guard, exercise
   release on zero-signal death proof. Record the authority, migration and
   performance evidence for the coordinator (R2/R3/R4).
2. **Add minimal durable recovery fields and fixtures.** Keep the current
   TaskStore commit edges. Cover finality, receipt matching and lossless
   migration before enabling the recovery path.
3. **Integrate guarded launches and exits.** Wire new/resumed worker PTYs,
   stop, deadline and daemon teardown. Verify spawn-before-commit and
   report-before-exit races with isolated fixtures.
4. **Reconcile and Resume.** Apply the leased startup pass, stable parent
   notice and checkout release. Resume with the recorded conversation and
   linked parent. Verify December rows, lease contention and restart replay.
5. **Expose recovery and verify rollout.** Wire **Interrupted** and
   **Release folder** through the existing agent-owned task controls.
   Complete the real-binary tests, mini rehearsal and scale checks.

## Slice 1 measurements

The scratch fixture in `scripts/stage5-process-probe.py` used the same
RunAtLoad and KeepAlive flags as the installed plist and no
AbandonProcessGroup. On macOS 26.7.3 (25G342), Darwin 25.6.0 arm64
(XNU 12377.161.15.701.48~2), both `kickstart -k` and `bootout` ended the
job process. In both cases the separate-session guard survived, observed
parent death, pipe EOF and SIGHUP, reaped the TERM-ignoring child with
SIGKILL, and published its receipt. The child's group probed `ESRCH` after
reap. The receipt was observed within 10.26 s of invoking `kickstart -k`
(already present when the replacement became ready) and within 0.75 s
of invoking `bootout`. The scratch job was removed after the probe.

With an unreaped zombie as the only group member, `killpg(pgid, 0)`
returned `EPERM`. After reaping it returned `ESRCH`. An EPERM result
leaves the row fenced pending another probe or receipt. In two local
SIGKILL runs the fixture kept the termination pipe writer open. The
guard saw reparenting and drained the child in a separate foreground
process group with the PTY and in a separate group without the PTY. The
PTY run additionally received SIGHUP. Each published its complete receipt
by atomic rename. This probe covers the kernel behavior. The live late
receipt and multi-group sweep scenarios still belong in the real-binary tests.

Stage 1(b) takes the destination task lease before loading the store
and keeps it during startup. Task host setup runs through
`spawn_blocking`. Active cutovers currently run first-import launch
validation again. Stage 5 must limit that validation to first import and
reconcile guarded and legacy local rows under the lease. The existing
startup reducer marks even fenced task rows Interrupted and writes a new
rotating backup on each start. Stage 5 must use one candidate and a
deterministic migration backup. The startup scan is linear in task,
session and delegation records and probes only the active/fenced
subset. The checkout recheck should use the held reservations rather
than repeat the startup scan. No pane or chat history is read.

## Recovery measurements

The 1(b) baseline imported a disarmed 23,766,998-byte copy with 824
tasks in 0.71 s of test time, with 121,585,664 bytes maximum resident
memory. The Stage 5 debug rehearsal used the 23,767,548-byte original
scratch copy under the source and destination task leases, on a blocking
thread.

The first recovery implementation opened and cut over the scratch store
in 715 ms, scanned it in 5.9 ms, sampled 103 candidates in 4.6 ms, and
wrote the 23.7 MB backup in 14.9 ms. Its candidate validation, encoding
and single commit took 2.89 s and wrote 23,780,270 bytes. The compiled
test took 3.74 s wall clock and used 150,093,824 bytes maximum resident
memory. Identical evidence on a second pass caused zero commits and left
the file bytes and revision unchanged.

The final version sampled 1,186 candidates, including legacy reports with
recorded identities, and changed 55 rows in its single commit. The compiled
test took 1.22 s wall clock and used 150,519,808 bytes maximum resident
memory. It spent 336 ms opening and cutting over the copy, 8.0 ms scanning,
5.3 ms probing, 15.8 ms backing up and 811 ms building and committing the
candidate. The result was 23,778,069 bytes. The second pass again performed
zero writes.

The same copy, with one synthetic task and delegation added, gave the
following debug timings. Each edge made one task-store write and synced
the new file once before the atomic rename.

| Edge | Elapsed | Bytes written |
| --- | ---: | ---: |
| Guarded launch | 0.995 s | 23,770,605 |
| Accepted report | 1.008 s | 23,771,382 |
| Guarded exit | 0.956 s | 23,771,413 |
| Delivery reservation | 0.975 s | 23,771,917 |
| Delivery acknowledgement | 1.014 s | 23,771,484 |

The isolated production binary passed the `SIGKILL` fixture. The first
replacement fenced the live group, observed drain and released the
checkout. The preserved conversation resumed under a new task session
and delegation round. The parent received the interruption, the accepted
pre-crash report and the resumed report once each. A standalone Blocked
report survived the crash. Two further restarts preserved the same task
store bytes and delivered no new notices. The original caller was refused
after Resume. The local owner released a missing-identity folder with its
diff and history intact. Its repeated attestation made no further change.
A paired phone, a stale request and an unconfirmed request were refused.

The production binary also passed the scratch `kickstart -k` rehearsal on
Mac17,7. The test paused the recorded guard until the replacement had fenced
its live session. The fence was visible 8.09 s after invoking kickstart.
After the guard continued and published its receipt, the checkout was
confirmed clear at 12.08 s from kickstart. The original descendant's group
was gone. A further kickstart and a bootout followed by bootstrapping a
replacement scratch plist with a fresh label preserved the store and parent
notices. Both scratch jobs were removed.

The GPUI shell passed 1,375 unit tests and 15 integration tests. The
71-pane attention-pulse budget passed. The recovery panel test confirmed
that the original interrupted conversation is selected and the checkout's
diff remains available while launch and Resume are fenced.

## Round 2 verification

The macOS process fixture checks the real PID 1 birth-lookup failure
(`EPERM`), root ownership through short BSD info, and the corresponding
reuse decision. The short-info size and offsets follow the Darwin SDK
layout. An owned fixture killed and observed with `WNOWAIT` verifies that
an unreaped zombie does not keep a drained guarded session fenced.

The real guard stops a TERM-responsive provider within the test's 1.25 s
bound. In the hard-kill fixture an explicitly paused guard reaches the
eight-second shutdown refusal while valid reports and another task command
complete. Killing the fixture owner before admission, with the test holding the PTY
open, leaves only an interruption receipt. The deadline test records a timeout after the real
guard drains the provider and its descendant. The hard-kill fixture also
asserts that the old report endpoint rejects connections while `serve` is
down, that recovery consumes receipts, and that subsequent restarts
preserve the single migration backup.

The round 2 scratch LaunchAgent reached the live fence 12.47 s after
`kickstart -k` and released the checkout at 16.49 s. The fixture replaced
its scratch plist with a fresh label and removed both jobs.

The real probe against the 23,767,548-byte copy confirmed all five December
launches had drained. Four PIDs had been reused by foreign users. PID 19140
and its old group were absent. The migration applied 55 changes across 1,186
observations in one commit and performed zero writes on the second pass.

| PID | Persisted task outcome |
| --- | --- |
| 1156 | Completed, with its existing report |
| 12785 | Stopped, with the stale running delegation reconciled |
| 17107 | Completed, with its existing report |
| 19140 | Completed, with its existing report |
| 68605 | Interrupted for its later active launch, with the older report preserved |

## Moved or dropped

- **Known limit carried forward from v6.** Darwin hides the environment marker
  for every Apple system binary. Only launcher-started zsh has an argv marker.
  After a guard is killed, other detached system-binary writers are visible
  only through the cwd fence. Writers with a cwd elsewhere are invisible.
- **Stage 6.** Design any journal/checkpoint once with the coupled
  task/PR/delivery transaction. Defer the versioned projection and delta
  stream to Stage 6's publication work. Keep the existing task view transport
  for this change.
- **Dropped.** Supervisor mode, cross-restart gate/release and rebind,
  protocol negotiation, receipt spool, Windows supervisor design and headless
  review/consult supervision. Restart survival for workers and terminals
  can be designed together later.
- **Dropped.** Request fingerprints, per-attempt capabilities and general
  send-back for another round. Recovery uses existing caller authorization
  and the interrupted worker's linked Resume.
