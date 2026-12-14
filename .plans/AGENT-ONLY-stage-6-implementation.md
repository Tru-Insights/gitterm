# TRU-150 · Stage 6 implementation: PRs, chat facts, phone policy and MCP

**TRU-150 · Implementation plan (plan only)**

The source of record is Stage 6 of the agent-only master plan
(`AGENT-ONLY-master-plan.md` at `dcf7b315`), with its Principal model, Store
handoff and Done checklist. This plan also builds on:

- the Stage 4 plan, revision 2 (`AGENT-ONLY-stage-4-implementation.md`). It
  assigns `github-accounts.json`, the PR and phone-delivery settings consumers
  and the removal of the frozen catalog selection fields to Stage 6;
- the Stage 5 plan in this tree (`.plans/AGENT-ONLY-stage-5-implementation.md`).
  It defers the coupled task/PR/delivery journal and the versioned task
  projection and delta stream to Stage 6;
- the owner decisions AGENT-ONLY, AGENT-OWNS-ALL, PHONE-DEFAULTS-HOST,
  PHONE-MODES, PHONE-WAKE-MODE, OVERNIGHT 12-14, PI-CHATS, CATALOG-PRINCIPALS,
  MACS-EDIT-EACH-OTHER and WORKER-SURVIVES-RESTART in `docs/agent-only.md`.

This plan does not restate those documents.

**Line references** are pinned to `a0c33cf8`, the Stage 5 branch head. That
head contains `origin/v6` at `3a4208fc` (1(a), 1(c), 2(b)), 1(b) round 5 and
Stage 5. It does not contain Stage 3, Stage 4 or 1(d). Slice 0 re-pins every
reference.

**Implementation starts only after these are on `v6`:** 1(b), 1(d), Stage 2,
Stage 3, Stage 4 and Stage 5. The master plan lists 1(b), 2, 4 and 5. This plan
adds 1(d), because deleting pane delivery (D4) and the client MCP token feed
(B4) is safe only when no chat or terminal runs in GPUI.

**Where Stage 6 touches earlier stages.**

- **Stage 4.** Stage 6 reuses Stage 4's handoff machinery unchanged: the
  `state_handoff.rs` helpers, the receipt states, the staging rename, the
  `stage4-floor.json` client floor and the `gitterm-stage4-stores` handshake
  list. It adds five handoff names to that list. Stage 6 consumers read the
  `HostSettings` snapshot for `pr_watch.auto_tell` and `delegations.auto_tell`
  in place of `task_executor::read_settings` on the desktop root
  (`src/agentd/pr_watch.rs:92-93`). Stage 6 also removes the frozen catalog
  selection fields (Stage 4 §7.6), but only after handoff P is `active`.
- **Stage 5.** The PR owner and plan-limit writer run inside the Stage 5
  executor under the same task lease. Stage 6 leaves the Stage 5 commit edges,
  receipts and Resume path unchanged. Stage 5 deferred the coupled
  task/PR/delivery journal to Stage 6, and this plan does not build one
  (§2.5): PR, delivery and task stores stay separate files, each with its own
  idempotent receipt, so no cross-file transaction is needed.
- **Stage 3.** The catalog lives in the agent root. Stage 6 never reads
  desktop `workspaces.json`. Where code here still reads it
  (`crates/gitterm-core/src/work/pr_watch.rs:140,1242,1658`), Stage 3 has
  already re-pointed it to the catalog. Slice 0 confirms this.

## 1. Inventory (done is measured against this list)

`S/` is `gpui/crates/shell/src/`, `C/` is `crates/gitterm-core/src/`, `A/` is
`src/agentd/`, and `B/` is `crates/gitterm-browser/src/`. The **desktop root**
is `config_paths::desktop_config_dir()` (`~/.config/gitterm-v6`). The
**agent root** is the agent's `store_dir`.

**The main finding.** 1(b) moved the PR loop, worker PR discovery, auto-tell,
fact writes, worker plan-limit writes and the browser into the agent process,
but not into the agent root. `AgentTaskHost::start` builds
`ServiceContext::production(root, ..)` from the desktop root (`A/task_host.rs:128`).
`LivePrs` uses `services.state_root()` (`C/work/pr_watch.rs:261-296`), and
`browser_profile_dir` is `<state_root>/browser-profile`
(`C/preview/service.rs:408-415`). So the agent writes all of these stores in
the **desktop** root today. Stage 6 moves them. Tasks
(`TaskLeases::open`, `A/task_host.rs:118`), `mcp-tokens.json`
(`A/mcp_credentials.rs:10`), `deliveries.json` (`A/local_host.rs:266`, rooted
at `store_dir` by `server.rs:2730`), `phones.json` and `phone-host.json`
(`A/phone_http.rs:136-140`, lease root) are already in the agent root.

### 1.1 PR watch, PR actions and GitHub accounts

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| P1 | `A/pr_watch.rs:10-36` (`run`), `:37-50` (worker scan, 5 s), `:51-131` (watch loop: 200 ms while a poll is due, else ≤5 s, `C/work/pr_watch.rs:338-347`); started at `A/task_host.rs:193-205,386-401` | agent | Agent PR owner on the **desktop** root | Same loop on the agent root (handoff R) |
| P2 | `C/work/pr_watch.rs:520,829,1020,1120,1142,1348,1403` (`pr-watch.json`), `:1045` (`pr-actions.json`), `:983,1460` (`merge-plans/`), `:984,1078,1504-1520` (`github-accounts.json`), `:130-160` (discovery inputs: task store, catalog, accounts, `chat-meta/`, `merge-plans/`) | core, run by the agent | Whole-file `pr-watch.json` save after each poll publish | Agent root. Saves coalesced to one per poll round (§4) |
| P3 | `C/work/pr_watch.rs:1187-1256` (`poll_worker_jobs_cached`) | agent | On any `tasks.json` or catalog stamp change, reloads the whole task store with `TaskStore::load_shared` (`:1207-1208`), about 23.7 MB | In-process task revisions from the executor (§4) |
| P4 | `C/find_watch.rs:153-161` | core, PR owner's watch registration (`C/work/pr_watch.rs:377`) | Watches desktop `chat-meta/`, `github-accounts.json`, `pr-watch.json` | Watches the agent root |
| P5 | `S/pr_live.rs:173-224` (`install`; non-test forces a mirror at `:180-181`), `:602-700` (confirm, execute, control forward), `:2504-2548` (`local_fact_writes`, `forward`, `accept_snapshot`) | GPUI | Mirror of the agent's `pr_watch_json` | Reads `WatchPrs` (§3). Keeps forwarding actions |
| P6 | `S/pr_live.rs:75` (`save_watch`), `:795-869` (`scan_workers`), `:870` (`mark_told`), `:903-945` (local `note_live_prs`, merge-plan write `:932`), `:1081-1098` (`read_accounts`), `:1155-1290` (`auto_tells`, `auto_tell_pr_news`; called each tick from `S/lib.rs:890`, returns early on mirror at `:1225`), `:228-286,329` (fixture loops, `cfg(test)`) | GPUI | Dead in shipped builds behind the mirror check, but compiled and linked | Deleted. Guarded (§5, slice 5) |
| P7 | `S/work_sidebar.rs:2794` | GPUI | Reads desktop `github-accounts.json` directly | Accounts come from the PR snapshot |
| P8 | `S/task_host.rs:1679-1740` (`merge_plan_set` writing desktop `merge-plans/`) | GPUI | Reachable only from GPUI's own task MCP ingress, which is unbound in shipped builds (`S/task_host.rs:723-766` are `cfg(test)`) | Deleted |
| P9 | `C/task_host/exec/effects.rs:896,965` | core, run by the agent executor | `merge_plan_set` and `merge_plan_get` resolve the root chat from desktop `chat-meta/` | Agent root |
| P10 | `src/config.rs:67-74`; `src/main.rs:7395,24222`; `src/work_prs.rs` | Iced | Reads accounts; polls worker PRs on Tick when writable | Historical. Fenced (§2.3) |
| P11 | `C/work/pr_actions.rs:142` | core | The error text says "fix github-accounts.json" | Names the agent-root path |

`github-accounts.json` has **no GitTerm writer**. Every match is a read. The
owner edits it by hand (decision O1).

### 1.2 Chat facts (`chat-meta/`)

All writes go through `chat_facts::runtime::write_facts`
(`C/chat_facts/runtime.rs:532-554`), plus `merge_plan::write_atomically` in
both `note_live_prs` copies. `facts_dir` is `C/chat_facts.rs:619`.

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| F1 | `C/work/pr_watch.rs:1803` (`Command::Note` → `note_live_prs` `:1366`), `:1810-1835` (`Command::FlushFacts` → `flush_live`, `C/chat_facts/runtime.rs:908`), `:1709-1735` (`read_pr_index` → `catch_up_workspace_prs`, `runtime.rs:1094-1111`), `:1302` (`record_worker_prs`, `runtime.rs:1260`), `:1309-1314` (parent bootstrap file) | core, run by the agent | Writes desktop `chat-meta/` | Agent root (handoff F) |
| F2 | `C/chat_facts/runtime.rs:564,713` (`ensure_issue_keys_backup`, `recompute_issue_keys`) | core, run by the agent | `chat-meta.bak-issue-keys-*` beside `chat-meta/` | Agent root. Existing backups are copied to recovery |
| F3 | `S/sessions.rs:3242-3248,3321` (**Index older chats** → `backfill_claude`, `runtime.rs:2145`) | GPUI | Shipped GPUI refuses with "PR facts are owned by the agent", so the button does nothing (a 1(b) regression against v6, §6) | New agent `BackfillFacts` action (§3) |
| F4 | `S/chat.rs:1034-1095` (`flush_live`; forwards when `LivePrs` is a mirror, writes locally when the global is absent), `S/chat.rs:1848` (pane `created_prs` → `note_live_prs`, forwarded) | GPUI | The local fallback is reachable when `LivePrs` is not installed | Fallback deleted. After 1(d) the agent derives both from its own chats |
| F5 | `S/find_sidebar.rs:3565-3585` (`catch_up_workspace_index`), `S/data.rs:1644,1059` (`read_live_chat_index`, reached through `TaskSource::resolve` `:131`) | GPUI | Gated by `local_fact_writes` or the mirror | Deleted |
| F6 | `S/workspace_config.rs:1066-1076` (`read_iced_chat_index` → `attach_facts`), called from `S/sessions.rs:1479`, `S/data.rs:1061`, `S/chat/background.rs:354` | GPUI read | Reads desktop facts to decorate the chat index | `ChatFacts` query by chat ID (§3). Stage 7 replaces the whole index |
| F7 | `src/main.rs:16368,16463,16526,24222` | Iced | `flush_live`, `backfill_claude`, catch-up and worker PRs. Only catch-up checks `is_read_only()` | Historical. Fenced |

Cadence today: the agent catch-up runs inside each PR refresh. Worker PR scan
runs every 5 s, gated by stamps. Backfill is the explicit button, in batches of
`BACKFILL_BATCH`.

### 1.3 Plan limits

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| L1 | `C/task_host/exec/launch.rs:1460-1495` (`poll_worker_plan_limits`, saves to `services().state_root()`), `A/task_executor.rs:340,385` | core, run by the agent | Agent writes desktop `plan-limits.json` | Agent root (handoff L) |
| L2 | `S/task_host.rs:958-959` (state exists only when `!task_read_only`), `S/task_host_launch.rs:1840-1945` (`save_live_plan_limits`, `update_live_plan_limits`) | GPUI | Shipped GPUI is always read-only (`S/task_host_mirror.rs:28-33`; takeover is `cfg(test)`, `:486-498`), so this is dead | Deleted |
| L3 | `S/lib.rs:5714-5730` → `S/task_host_launch.rs:1917-1925` (`routing_pin_changed`) | GPUI | The state is `None`, so a pin change is **silently dropped** in shipped GPUI (1(b) regression against v6) | `SetRoutingPin` on the agent (§3) |
| L4 | `S/lib.rs:5686-5695` (`refresh_usage_limits` reads desktop `plan-limits.json`), `S/lib.rs:5604-5630` (Codex limits read from provider rollouts), `S/task_host.rs:1335-1345,2551` (MCP `plan_limits` effect, dead) | GPUI | Direct file read | `GetPlanLimits` snapshot. The Codex rollout read moves with Stage 7 provider parsing (O6) |
| L5 | `src/main.rs:9098` (`save_plan_limits`) | Iced | Writer | Historical. Fenced |

### 1.4 Delivery: auto-tell, task results, pane delivery and phone

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| D1 | `A/local_host.rs:266,313,1835` (`deliveries.json`) | agent | Agent root | Kept in place |
| D2 | `C/work/pr_watch_delivery.rs:21-36` (`pr-deliveries.json`), loaded at `A/pr_watch.rs:87` from `live.root` | core, run by the agent | Desktop root | Agent root (handoff R) |
| D3 | `C/tasks/store.rs:1470-1494` (`agent_outbox`) | core, run by the agent | Agent task store (1(b)) | Kept in place |
| D4 | Agent: `A/local_host.rs:623` (`set_pane_chats`), `:688` (`deliver_to_pane`), `A/mcp_proxy.rs:25` (`AppConnection.panes`), `A/server.rs:878-879`, `A/pr_watch.rs:76-84` (pane recipients). GPUI: `S/task_host_mirror.rs:801-1005` (writes `pane-deliveries.json` in the desktop root, `:889,1005`), `S/task_host_agent.rs:372,433`. Proto: `PaneChats`, `DeliverToPane`, `PaneDeliveryResult` (`agent.proto:465,491,640`) | agent + **GPUI, live** | The agent asks GPUI to type a result into an app-hosted pane. GPUI keeps the only receipt ledger | Deleted after 1(d). The ledger is resolved into agent receipts once (handoff Q) |
| D5 | `S/task_host_delivery.rs:44-172,403` (`deliver_results`, `chat_turn_ended`, `flush_chat`), gated by `delivers()` `:139`; `S/task_host_agent.rs:672` (`reserve_agent_delivery`) | GPUI | Dead: always read-only in shipped builds | Deleted |
| D6 | `A/phone_http.rs:130-160` (listener, lease, `phones.json` in the agent root), `:59-66` (one-time import from the desktop root), `A/server.rs:676-716` (wiring), `C/remote/phone/phone_push.rs:201-347` and `A/server.rs:709-714` (APNs), `A/keep_awake.rs:7-60`, `A/server.rs:2768` (sleep prevention) | agent | Done by 1(b) | Kept. Re-checked by the guard |
| D7 | `S/phone.rs:517-640`, `S/local_agent.rs:85-93,236-275` | GPUI | Phone panel: List, Create pairing, Revoke and enable toggle over gRPC. No bind, file or push | Kept (client UI) |
| D8 | `S/notifications.rs:474-490,646`; `C/attention_notifications.rs:115-146`; `src/main.rs:15138,23830` | GPUI and Iced decide and present | Desktop "needs you" notifications | **Stage 7** (decision O9). Not changed here |

### 1.5 Managed browser, MCP binds, credentials and the proxy

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| B1 | `A/task_host.rs:83-120` (binds under the lease; `LoopbackEphemeral` is `cfg(test)`, `:91-99`), `A/config.rs:23-25,52-88` (`127.0.0.1:8798`/`:8799`, loopback only) | agent | Agent binds task and browser MCP | Kept. A bind failure is reported per subsystem (§3.3) |
| B2 | `A/mcp_credentials.rs:10-110` (`mcp-tokens.json`, 0600, `.mcp-tokens.lock`), `A/task_host.rs:126-146`, `A/task_executor.rs:75-76` (worker env) | agent | Agent-issued, agent root | Kept |
| B3 | `A/mcp_proxy.rs:42-84` (proxy bind and per-process bearer), `A/local_host.rs:785-796` (proxy URLs in Claude chats), `A/browser_host.rs:19-95` (browser admission) | agent | Agent proxy reaches only agent backends in shipped builds (`mcp_proxy.rs:163-198`) | Kept |
| B4 | `A/mcp_proxy.rs:90-133` (`validate_hello` rejects app MCP URLs in non-test), `:199-` (`cfg(test)` forward to an app backend); `TaskHostHello` MCP fields (`agent.proto:469-476`), `A/local_host.rs:1490-1493` (`register`); the agent-to-app `TaskMcp` event (`agent.proto:490`) consumed by `S/task_host_agent.rs:383-405` (`from_local_owner`) | agent + GPUI | App registration is test-only. **The agent still sends its task and browser MCP URLs and tokens to the desktop client** | Test branch deleted. The agent stops sending service tokens to clients. A `TaskHostHello` with MCP fields gets a specific conflict |
| B5 | `C/preview/service.rs:408-415`; `B/browser_control.rs:1042-1090` (Chrome launch, `--user-data-dir`), `:4063-4067` | core and browser crate, run by the agent | Profile in the **desktop** root | Agent root (handoff B) |
| B6 | `S/task_host.rs:723-766` (test MCP hosts), `S/task_host_mirror.rs:491-620` (`resume_task_host`, `resume_browser_host`, `cfg(test)`), `S/task_host_agent.rs:83-100` (`start_agent_link`, invoked at `S/task_host.rs:1034`, sends empty servers), `S/browser.rs:30-70` (`LocalHost`, `cfg(test)`), `S/task_host.rs:1136-1160` (`Host::Local`, `cfg(test)`) | GPUI | Dead or test-only. The test code keeps `gitterm_browser` launch and bind in GPUI's dependency graph | Deleted. Tests move to agent fixtures |
| B7 | `S/lifetime.rs:154-160,710` (`check_desktop_browser` → `B/browser_control.rs:3932-3962`) | GPUI | Read-only check that desktop `browser-profile` is released | Moves into the agent's handoff B quiescence check. Deleted from GPUI |
| B8 | `src/main.rs:21202-21235`; `C/task_mcp.rs:574-592` (`GITTERM_TASK_MCP_TOKEN` or random) | Iced | Binds its own browser and task MCP with its own profile | Historical. Fenced |
| B9 | `S/task_host.rs:676-681` (`ServiceContext::preview`), `C/preview/service.rs:278` (`TaskMcpNamespace::fresh`) | GPUI Preview | Preview task services in the GPUI process | Isolated Preview agent (decision O5) |

### 1.6 Catalog cleanup assigned by Stage 4

| ID | Where | Destination |
|---|---|---|
| K1 | Frozen catalog selection fields `active_workspace`, `active_tab`, `collapsed_issue_groups`, `collapsed_repo_groups` (Stage 4 §2.1, §7.6) | Dropped from the active catalog schema once handoff P is `active`. Their bytes stay in the Stage 4 source backup |

### 1.7 Assigned to other stages

- Desktop notification decisions (D8) and provider transcript discovery,
  including the Usage page's Codex rollout read (L4): **Stage 7**.
- The GPUI log server (`S/task_host.rs:794`, unauthenticated preview-log HTTP):
  **Stage 8** content.
- Phone creation actions: none exist. Any later one uses the same service
  APIs and grants.

Done means: every GPUI row is deleted or re-pointed to the service in §3, each
with its slice's test. Every agent row writes only the agent root. Every Iced
row is covered by the fence test.

## 2. One-time transfer

### 2.1 Handoffs

There are five handoffs, one receipt each, run by the Stage 4 state writer.

| Handoff | Sources (desktop root) | Destination (agent root) | Source afterwards |
|---|---|---|---|
| **R: PR state** | `pr-watch.json`, `pr-actions.json`, `pr-deliveries.json`, `merge-plans/`, `github-accounts.json` | the same names | Moved to `stage6-archive/<receipt>/` (see below) |
| **F: chat facts** | `chat-meta/`; `chat-meta.bak-issue-keys-*` | `chat-meta/`; backups to `stage6-recovery/` | Kept in place, historical |
| **L: plan limits** | `plan-limits.json` | `plan-limits.json` | Kept in place, historical |
| **Q: pane receipts** | `pane-deliveries.json` | Merged into `deliveries.json` as final receipts | Kept in place, historical |
| **B: browser profile** | `browser-profile/` | `browser-profile/` | Renamed into the agent root (decision O2) |

R moves its sources out of the legacy lookup path, as 1(b) does for
`tasks.json`. A pre-Stage-6 agent started by mistake would otherwise reload
`pr-watch.json` and `pr-deliveries.json` and could tell the same PR news again.
With the files archived it sees an empty watch, and auto-tell needs a watched
PR, so it tells nothing. F and L have no outward side effect, so their sources
stay in place as history.

The agent switches the PR owner, fact writers, plan-limit writer and browser
controller to the agent root at one point: when R, F and L are all `active`.
Until then they run on the desktop root exactly as today. Q and B activate
independently.

### 2.2 Backup, atomicity and unknown fields

- **Writer lock.** All handoffs run on the Stage 4 writer under
  `.stage4-state.lock` in the agent root, on a blocking thread, with no catalog
  or registry lock held while waiting.
- **Staging and activation** follow Stage 4 §2.2 exactly: write into
  `stage6-staging/<handoff>-<id>/`, fsync, write a `staged` receipt with the
  source identity (dev, inode) and per-file size, mtime and SHA-256, rename
  into place, sync the parent, add the handoff to the floor, then mark the
  receipt `active`. Readers use a store only when its receipt is `active`.
  Source and destination roots must be separate, with no link
  (`state_lock::separate_agent_root`).
- **Bytes are copied verbatim.** The transfer never parses and rewrites a
  file, so unknown fields survive the move. `ChatFacts` keeps unknown keys on
  later saves (`C/chat_facts.rs:102-103`). `WatchFile` (`C/prs.rs:768`) and
  `PlanLimitsFile` (`C/plan_limits.rs:1674`) do not, and never did: the agent
  already rewrites both on every save. Stage 6 keeps that behaviour and says
  so (§6).
- **Facts validity.** A fact file that fails `load_facts`, or a merge plan
  that fails `read_plan`, is copied unchanged and listed in the receipt, as
  `verify_changed` already skips it (`C/work/pr_watch.rs:190-218`). Partial
  issue-key backups and `.chat-meta.issue-keys-incomplete-*` go to
  `stage6-recovery/` and are never read as active facts.
- **Backup.** R's archive is its backup. F, L and Q sources stay in place, and
  the receipt records their digests. Stage 4 already backs up nothing here, so
  there is no second full-tree copy.
- **Profile.** B is a same-volume directory rename. A cross-volume agent root
  is refused with an actionable error, and the profile stays where it is.
  Cache directories are not special-cased.
- **Q merge.** Each `pane-deliveries.json` entry carries the agent's delivery
  ID. It becomes a final `deliveries.json` receipt with its recorded outcome,
  so the agent never re-sends it. An entry that names no known delivery is
  kept in the receipt as provenance only.

### 2.3 Fencing old writers, per handoff

Every handoff takes the source `.task-host.lock` before the final read (shared
with the 1(b)/Stage 4 handle already held in the agent process). That stops
Iced (P10, F7, L5, B8) with its existing busy error. Each Stage 6 GPUI names
`r,f,l,q,b` in `gitterm-stage4-stores`. The agent ends any local session that
does not name an activating handoff before it activates, and refuses it after.
The generic floor check in the GPUI launcher (Stage 4 slice 2) covers the
agent-down case.

| Handoff | Live writers today | Fence before the final read |
|---|---|---|
| R | Agent PR owner (watch, actions, deliveries, `merge_plan_set` through the executor). The owner hand-edits accounts | Cancel the PR owner and await `LivePrs::finish` (`A/pr_watch.rs:33-35`). Hold the executor mutex so `PrWatchAction` and `merge_plan_set` queue behind the handoff. Re-digest `github-accounts.json` at activation. A mismatch is a retryable conflict |
| F | Agent fact writers (F1, F2, P9). GPUI writes only through the absent-`LivePrs` fallback (F4) | Same PR owner stop and executor hold. Older GPUIs are refused by the floor before activation |
| L | Agent executor (L1) | Executor mutex held. `PlanLimitsState::begin_save` drained first |
| Q | **GPUI only**, without a lock, on receipt of `DeliverToPane` | The agent stops issuing `DeliverToPane`, waits for outstanding `PaneDeliveryResult` up to 10 s, then ends every local session that does not name `q`. A disconnected GPUI receives no delivery, so it cannot write the ledger |
| B | Chrome started by the agent's `BrowserController` | Stop browser MCP admission and close the controller. Require `verify_profile_released` (`B/browser_control.rs:3932-3962`). If a live Chrome holds `SingletonLock`, show "Close the GitTerm browser to finish moving it" and retry later. The browser subsystem stays unavailable until B is active |

A handoff that cannot fence shows its reason and leaves that store inactive.
The other stores and subsystems keep running.

### 2.4 Second run and triggers

- An `active` receipt for the same canonical source returns at once without
  reading the source (Stage 4 §2.3). A `staged` receipt resumes. A different
  source or an unknown state is refused.
- Edits to the historical files after activation are never re-imported. The
  agent reports divergence once per start. There is no `--replace`.
- A second run of R finds the sources in the archive and the receipt `active`,
  and does nothing.
- **Triggers.** The first local-owner handshake of a Stage 6 GPUI runs R, F,
  L, Q and B in that order, with the "Moving PR and chat data" state and retry.
  Headless hosts run `gitterm-v6-agent state-activate`, which now includes R, F,
  L and B. Q needs no GPUI: on a headless host the ledger is read as-is,
  because no GPUI is connected to write it.

### 2.5 Coupled mutations

The master plan asks for the 1(b) task lease to cover coupled task, PR and
delivery mutations. They already run in one process under that lease. Each
store has its own idempotent receipt: PR cursor and told marks
(`mark_told`, `C/work/pr_watch.rs:1342`), `pr-deliveries.json` pending
entries, `deliveries.json` and the task outbox. A crash between two of them
replays by receipt, which `AutoTell::tick` and the outbox already do. No
cross-file journal is added. Uncertain prior results (a delivery reserved
but not acknowledged) are finished or marked conflicted by the existing
receipt checks before any resubmission.

## 3. Wire contract

All changes are additive in `proto/gitterm/agent/v6/agent.proto`. No existing
field, number or RPC changes. Old phones and old remote Macs keep every RPC
they use today. An old local GPUI gets "Update app" once a Stage 6 handoff is
active (§2.3).

### 3.1 Capabilities and services

New `Handshake` capabilities, each advertised only when served:
`prs_v2`, `chat_facts_v1`, `plan_limits_v1`, `facts_backfill_v1`. `pr_watch`
stays.

- **`WatchPrs(WatchPrsRequest { resume_revision, page_size })`** streams a
  paged initial snapshot, then ordered deltas: PR rows keyed by PR ID and
  grouped by repo, merge plans keyed by root chat, accounts, the
  `facts_changed { chat_ids }` list, the PR error, and a `reset` when the
  cursor is too old. Page size is capped at 200 rows.
- **`ListChatFacts(ListChatFactsRequest { chat_ids })`** returns facts for at
  most 500 chat IDs. It replaces F6's file reads. Stage 7 replaces it with
  paged Find.
- **`PlanLimits`**: `GetPlanLimits` returns the policy report and the file
  projection. `SetRoutingPin { pin, request_id }` replaces L3. Both read and
  write the agent's in-memory state and save through the existing
  `begin_save` single flight.
- **`BackfillFacts`** is a `HostAction` (`start`, `cancel`) with progress on
  `WatchPrs`. It runs `backfill_claude` in the agent in batches.
- **`TaskControl.PrWatchAction { command_json }`** stays for confirm,
  execute, control, review, note and flush. `Note` and `FlushFacts` from a
  client are accepted for compatibility. After 1(d) the agent produces them
  itself from its own chats.
- **`WatchTasksEvent.pr_watch_json`** stays populated for a subscriber that
  does not send the new additive `WatchTasksRequest.pr_deltas = true`. It is
  coalesced to at most one per second.
- **Subsystem readiness.** `HandshakeResponse` gains
  `repeated SubsystemStatus { name, ready, error }` for `tasks`, `prs`,
  `facts`, `plan_limits`, `browser`, `task_mcp`, `browser_mcp` and `phone`. A
  bind error disables only its own subsystem.

### 3.2 Rejected and retired calls

- `TaskHostHello` with a non-empty MCP URL or token: `FailedPrecondition`
  "Update GitTerm to use the agent's task and browser services" (exists in
  `validate_hello`; it becomes the only branch).
- `PaneChats` and `PaneDeliveryResult` after Stage 6: `FailedPrecondition`
  "Pane delivery is retired; results go to the agent chat". Unknown legacy
  fields on reads are accepted and ignored.
- The agent no longer emits the `TaskMcp` event (B4). Its proto message
  stays, unused, for old clients.

### 3.3 Authorization per principal

Principals follow the master plan and CATALOG-PRINCIPALS. "Shared bearer" is
another of the owner's Macs.

| Operation | Local owner | Desktop shared bearer | Paired phone | MCP caller |
|---|---|---|---|---|
| `WatchPrs`, `ListChatFacts` | yes | yes, only rows for this host's catalog workspaces | no | no (tools only) |
| PR confirm, execute, control, review | yes | yes; `execute` requires a confirm token bound to the same principal and request | no | no |
| `SetRoutingPin` | yes | yes (the pin is work routing, not permission policy) | no | no |
| `GetPlanLimits` | yes | yes | no | `plan_limits` tool, read only |
| `BackfillFacts` | yes | yes, for this host's catalog roots | no | no |
| `state-activate`, handoff retry | yes | no | no | no |
| `merge_plan_set` / `merge_plan_get` | n/a | n/a | no | yes, within the caller's own chat tree (existing caller admission) |
| Browser tools, `html_preview` | `BrowserUi` as today | `BrowserUi` as today | no | yes, through `browser_host` admission (`A/browser_host.rs:30-58`) |
| Phone list, attach, start, pair, revoke | as 1(b) | as 1(b) | as 1(b), PHONE-MODES tiers | no |

An MCP credential (`mcp-tokens.json`, the proxy bearer) carries no PR action,
settings, pin or catalog authority. A phone credential carries none of the
above. A proxy from a local socket cannot raise either. Slice 2 confirms the
shared-bearer rows against what `TaskControl` accepts in v6 today and changes
none of them.

## 4. R4 budgets at real size

Sizes: 70 panes, about 40 workspaces, thousands of chats and fact files, a
10,000-event chat, the 23.7 MB task store (Stage 5 fixture) and an assumed 150
watched PRs. Slice 0 measures the real counts on a fixture copy the
coordinator makes. Workers never read `~/.config/gitterm-v6`.

**PR polling.** Cadence is unchanged: 120 s per open-workspace PR, 600 s
parked, 30 s while checks are pending (`C/prs.rs:44-50`), with a 20 s `gh`
timeout and 90 s poll deadline. Each due PR costs one conditional `gh api`
request with its ETag, and a 304 costs no rate limit (`C/prs.rs:11-12`). At
150 open PRs the worst case is 1.25 requests per second, mostly 304s. Budget:

- an idle owner with no due PR wakes at most every 5 s and does O(1) work: no
  directory listing, no file read, no `stat` beyond watch-token checks.
  Discovery listings of `chat-meta/` and `merge-plans/` happen only when the
  watch token for those directories changes;
- the worker PR scan reads no task-store file after startup (P3). The
  executor hands it the changed task IDs and revision in process, so the work
  per task commit is proportional to the tasks that changed, not to the 23.7 MB
  store;
- auto-tell recipients are recomputed on chat activity changes, not rebuilt
  from every chat each wake (`A/pr_watch.rs:70-85`).

**Persistence.** No whole-store write per event.

- `pr-watch.json`: one save per poll round (all PRs that came due together),
  plus one per explicit user action. Today it can save after each publish.
- Facts: one file per affected chat, written on turn end, a PR note or a
  worker PR. Never per chat event. Transcript catch-up stays incremental by
  `TranscriptInputs`, so a 10,000-event chat is not rescanned on each turn.
- `plan-limits.json`: one save per changed reading, single flight.
- `pr-deliveries.json` and `deliveries.json`: one write per delivery batch.
- PR events never write `tasks.json`.

**Publication and fan-out.** Today each PR change encodes the whole PR
snapshot, including the chat index with facts for every chat, and sends it to
every `WatchTasks` subscriber. With thousands of chats that is megabytes per
change. With `WatchPrs`:

- one changed PR is one row delta (a few KB) per subscriber;
- a fact change sends chat IDs only, and a client re-queries only the IDs it
  shows;
- a reconnect gets a paged snapshot (≤200 rows per page) or a reset;
- the legacy `pr_watch_json` goes only to subscribers without
  `pr_deltas`, at most once per second;
- GPUI updates only the affected Work sidebar row, task row or PR card. No
  `refresh_windows`. The 71-pane
  `idle_redraw_tests::big_workspace_attention_pulse_budget` passes unchanged;
- APNs sends stay one push per phone per notable event, with the existing
  debounce.

**Delivery with the desktop closed.** Auto-tell, the outbox and phone delivery
run in the agent with zero clients. A detached recipient keeps its pending
delivery, which is retried by receipt.

**Transfer cost.** Off the main thread, linear in files. F copies every fact
file once. B is one rename. Slice 0 records bytes, file counts and duration on
the fixture. Slice 4 checks it stays under 10 s for the measured fact count,
and reports a breach as a blocker rather than shipping it.

## 5. Slices, in order

Each slice lists the tests that fail if it is reverted.

**0. Preconditions and re-pin.** Merge `origin/v6` (never rebase). Confirm
1(b), 1(d), Stages 2 to 5 are ancestors and that Stage 4's `state_handoff.rs`
and floor exist. Re-pin §1. Measure the fixture: PR count, `pr-watch.json`
size, fact file count and bytes, `browser-profile/` size, and whether the
agent root and desktop root share a volume. Verify whether Preview chats have
task tools (B9). Record any changed rows in the PR. No code.

**1. Explicit work root, no behaviour change.** Add an explicit work-state
root to `LivePrs`, `AutoTell`, the worker plan-limit saver, the task effects
(`merge_plan_set`/`get`), the fact writers, the find watch registration and
`browser_profile_dir`, still passed the desktop root. Remove those uses of
`ServiceContext::state_root()`.
Tests: `work_root_is_explicit` (a fixture where the work root differs from
the services root: every PR, fact, limits, delivery and profile write lands in
the work root, and nothing in the services root); a source guard listing these
call sites so a new `state_root()` use fails.

**2. Additive wire and the two 1(b) regressions.** Agent: capabilities,
`WatchPrs`, `ListChatFacts`, `PlanLimits`, `BackfillFacts`, subsystem
readiness, `pr_deltas` on `WatchTasks`, and the principal checks. GPUI: the
Usage pin calls `SetRoutingPin`, **Index older chats** calls `BackfillFacts`.
Tests: `routing_pin_round_trip` (pin set from GPUI is saved by the agent and
read back); `backfill_runs_in_agent`; `pr_delta_one_row` (one PR change
gives one row and no index); `facts_changed_scoped`; `legacy_pr_watch_json`
(a subscriber without `pr_deltas` still gets the full snapshot);
`stage6_principals` (each row of §3.3, with the phone and MCP caller denied
and the local owner as positive control); `subsystem_bind_error_scoped`
(occupied 8799 leaves `tasks` and `prs` ready and `browser_mcp` not ready).

**3. Incremental agent internals (R4).** In-process task revisions for the
worker scan, event-driven recipients, coalesced watch saves.
Tests: `pr_owner_reads_no_task_file` (after startup, 100 task commits cause
zero task-store reads by the PR owner); `idle_pr_owner_no_listing` (ten idle
minutes with no due PR give zero directory listings, using the existing
listing counter); `one_watch_write_per_round` (20 PRs due together give one
`pr-watch.json` write); the 71-pane budget.

**4. Transfer.** Handoffs R, F, L, Q and B with receipts, archive, floor names
and the root switch. K1 cleanup when P is `active`.
Tests: `import_r_archives_sources` (sources moved to the archive, bytes
identical at the destination, unknown top-level keys present);
`import_f_keeps_unknown_and_corrupt` (a fact file with an unknown key and a
corrupt one both arrive byte-identical, and the corrupt one is listed);
`import_l`; `import_q_no_resend` (a ledger receipt prevents re-delivery of
that delivery ID); `import_b_rename` and `import_b_waits_for_chrome` (a live
`SingletonLock` keeps B pending and the browser subsystem not ready);
`import_*_interrupted` at staged and after rename; `stage6_second_run_noop`
(byte-identical stores, the source made unreadable); `stage6_old_writers_fenced`
(Iced gets busy; a Stage 5 GPUI is ended and then refused; a pre-Stage-6 agent
started on the archived desktop root tells nothing); `root_switch_atomic` (no
write to the desktop root after R, F and L are active);
`accounts_edit_conflict` (an edit to `github-accounts.json` between final
read and activation retries); `k1_fields_dropped_after_p`.

**5. GPUI cutover, deletions and guard.** GPUI reads only `WatchPrs`,
`ListChatFacts` and `PlanLimits`. Delete P6, P7, P8, F4's fallback, F5, F6's
file read, L2, L4's file read and the dead MCP effect, D5, the GPUI half of
D4 with its ledger writer, B6 and B7. Agent: stop the `TaskMcp` event, delete
pane delivery and the `cfg(test)` app-backend branch of the proxy, reject
`PaneChats` and `PaneDeliveryResult`. Move the deleted GPUI tests to agent
fixtures.
Guard (extends the 1(b) task and phone guards): no symbol in the shipped GPUI
graph for `LivePrs::save_watch`, `write_facts`, `backfill_claude`,
`catch_up_workspace_prs`, `record_worker_prs`, `PlanLimitsState`,
`PlanLimitsFile::save`, `merge_plan::write_plan`, `write_atomically` on
`pane-deliveries.json`, `BrowserController::launch`, `task_mcp::prepare*`,
`browser_mcp::prepare*`, `fresh_token`, `ListenerBind`; and no GPUI use of the
file names `pr-watch.json`, `pr-actions.json`, `pr-deliveries.json`,
`plan-limits.json`, `github-accounts.json`, `chat-meta`, `merge-plans`,
`pane-deliveries.json`, `browser-profile` or `mcp-tokens.json`. A negative
control (a planted call) shows the guard fails.
Tests: the guard; `pane_delivery_rejected`; `no_tokens_to_client` (a local
GPUI session receives no MCP URL or token); `client_closed_parity` (with GPUI
closed: PR discovery, a worker PR attaches to its parent, auto-tell into an
idle agent chat once, task result delivery once, phone push).

**6. Agent-down behaviour and release proof.** An isolated GPUI launch and
quit with no agent creates no task, PR, fact, limits, delivery or phone file,
no localhost listener and no browser process. GPUI shows the last PR and task
state as stale and disables PR actions, the pin and backfill with an
actionable status. Then: mixed versions (old remote Mac, old phone), port
conflicts on 8798, 8799 and the phone port, restart after each migration
write, mobile cold start and revocation, cross-caller credential isolation,
legacy backend forwarding rejected, and the scale runs in §4 with the desktop
focused, unfocused and closed. Run build, test, lint and format with real exit
codes.

## 6. Behaviour changes versus v6

1. **PR, fact, plan-limit and profile files move to the agent root.** The
   desktop copies become history. Editing them changes nothing.
2. **`github-accounts.json` is edited in the agent root** (O1). The error text
   names the new path.
3. **The routing pin works from the Usage page again.** v6 saves it in GPUI.
   On the 1(b) branch it is silently dropped (L3).
4. **Index older chats works again.** v6 runs it in GPUI. On the 1(b) branch
   it shows "PR facts are owned by the agent" (F3). It now runs in the agent,
   with progress.
5. **Pane delivery is gone.** Results and PR news go to agent-hosted chats
   only. After 1(d) there are no app-hosted panes, so nothing is lost.
6. **Clients no longer receive task or browser MCP tokens.** Nothing in GPUI
   needs them after 1(d).
7. **The managed browser profile moves** (O2). Sign-ins come with it. The old
   path is empty.
8. **PR updates on the wire are deltas** for new clients. Old remote Macs
   still get the full snapshot, at most once per second.
9. **Each Stage 6 install is one-way.** A pre-Stage-6 GPUI is refused, and a
   pre-Stage-6 agent sees an empty PR watch.
10. **`pr-watch.json` and `plan-limits.json` still drop unknown top-level
    keys on save**, as v6 does. The transfer itself keeps them.
11. **A port conflict on one MCP listener no longer blocks task ownership.**
    Today a failed browser bind fails `AgentTaskHost::start`
    (`A/task_host.rs:83-120`). Now only `browser_mcp` is unavailable. This
    needs O8.
12. Unchanged: PR cadence, automatic discovery, auto-tell with no clients,
    phone pairing, PHONE-MODES, desktop notifications (Stage 7).

## 7. Open decisions

Items marked **technical** are calls the coordinator can make. The others
change something the owner sees.

1. **O1 · Where `github-accounts.json` is edited.** (a) Hand-edited file in
   the agent root, imported once; or (b) a `github_accounts` group in Stage 4
   `HostSettings` with a small editor. **Recommend (a):** v6 has no editor and
   the file is rarely edited; (b) can follow. *Owner, low stakes; the
   coordinator can decide and tell her.*
2. **O2 · Move or copy the browser profile.** Move (same-volume rename) keeps
   one profile and its sign-ins. A copy doubles disk use and leaves two
   profiles that drift. **Recommend move**, after the Chrome quiescence check.
   *Technical.*
3. **O3 · Where to fix the two 1(b) regressions (pin, Index older chats).**
   If 1(b) has not merged, fix them in 1(b). Otherwise they ship in Stage 6
   slice 2, and the interval is a known gap in the status report.
   **Recommend fixing in 1(b)** if still open. *Technical.*
4. **O4 · Stage 6 waits for 1(d).** Needed for D4 and B4. **Recommend yes.**
   *Technical.*
5. **O5 · Preview mode's task services.** GPUI Preview builds task services in
   its own process (B9). AGENT-ONLY allows no app host, Preview included.
   **Recommend an isolated Preview agent** on its own scratch root, as Stage 4
   uses for Preview settings. Slice 0 first checks whether Preview binds
   anything today. *Owner: it touches the AGENT-ONLY rule for a dev mode.*
6. **O6 · The Usage page's Codex rollout read** stays in GPUI until Stage 7
   moves provider parsing. It is a read of provider data and writes nothing.
   **Recommend deferring.** *Technical.*
7. **O7 · Issue-key backup directories** go to agent `stage6-recovery/`, not
   active facts. *Technical.*
8. **O8 · Scoped MCP bind failures.** Let a browser or task MCP bind failure
   disable only its subsystem, so tasks and PRs keep running. This changes
   today's all-or-nothing start. **Recommend yes.** *Technical.*
9. **O9 · Desktop notification decisions stay in Stage 7.** The master plan
   lists notifications under both Stage 6 and Stage 7. Stage 6 covers phone,
   push and durable delivery. *Technical.*
10. **O10 · Auto-tell settings** read from the Stage 4 `HostSettings`
    snapshot. *Technical.*

Skipped as out of scope: a cross-store journal (§2.5), a `--replace`
re-import, a profile editor, Find and transcript discovery (Stage 7), the
log server (Stage 8).
